use super::*;
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Announced {
    ids: HashSet<Arc<str>>,
    order: VecDeque<Arc<str>>,
}
impl Announced {
    pub(super) fn insert(&mut self, id: &str) -> bool {
        let id = Arc::<str>::from(id);
        if !self.ids.insert(id.clone()) {
            return false;
        }
        self.order.push_back(id);
        if self.order.len() > 4096
            && let Some(oldest) = self.order.pop_front()
        {
            self.ids.remove(&oldest);
        }
        true
    }
}

impl Feed {
    pub(super) fn notification_subject(&self, id: &str) -> Result<Value> {
        if let Some(subject) = self.shared.coordination.notification_subject(id) {
            return Ok(subject);
        }
        // A checkpoint or external replacement may predate the next replay
        // generation. Reselect under the writer fence instead of trusting
        // the cached reader. Standalone feeds have no writer to publish.
        if self.shared.publication.get().is_some() {
            return self
                .shared
                .coordination
                .locked(self.root(), &self.shared, |journal| {
                    Ok(journal.state().notification_subject(id))
                })
                .map_err(internal);
        }
        Ok(self
            .sources()
            .model
            .feed_subjects()?
            .get(id)
            .cloned()
            .unwrap_or_default())
    }

    /// Startup order matches notificationFeed.start. Replayed settlements
    /// must honor even the dedupe keys whose payloads have been evicted.
    pub fn recover(&self) -> Result<()> {
        self.serialized(|| {
            let mut inbox = self.inbox()?;
            let records = records::list_records(self.root()).map_err(store_error)?;
            self.active.lock().clear();
            for record in &records {
                self.remember(record);
            }
            self.catch_up(&mut inbox)?;
            for record in &records {
                self.reconcile(text(&record["controllerId"]), None)?;
            }
            for record in &records {
                self.tick(text(&record["controllerId"]), &inbox)?;
            }
            // Scheduling can itself queue receipts before delivery starts.
            self.refresh_inbox(&mut inbox)?;
            for cid in inbox
                .controllers()
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
            {
                self.rewrite(&inbox, &cid)?;
                if let Some(owner) = self.sources().model.feed_owner(&cid)?
                    && !self.recover_wake(&mut inbox, &cid, text(&owner["sessionId"]))?
                    && !records.iter().any(|r| r["controllerId"] == cid)
                    && legacy::eligible(&inbox, &cid)
                {
                    self.inbox_changed(&inbox, &cid);
                }
            }
            Ok(())
        })
    }

    pub(super) fn observe_instruction(&self, record: &Value) {
        if let Some(cid) = record["wake"]["controllerId"].as_str()
            && record["wake"].get("attentionEpoch").is_some()
            && self.note_wake(record)
        {
            self.announce(cid);
        }
        let worker = text(&record["targetSessionId"]);
        let Some(changed) = self.producer.lock().observe(record) else {
            return;
        };
        if changed
            && record["brokerOwned"] != true
            && (record["status"] == "undelivered"
                || record["status"] == "queued" && record["holdReason"] == "human-controller")
        {
            let reason = if record["status"] == "undelivered" {
                "undelivered"
            } else {
                "human-controller"
            };
            let draft = json!({"kind":"delivery","severity":"warning","dedupeKey":format!("delivery:{}:{reason}",text(&record["id"])),
                "summary":format!("instruction {}: {}",text(&record["status"]),record["holdReason"].as_str().unwrap_or("undelivered")),
                "refs":[record["id"],record["messageId"]]});
            let _ = self.produce(worker, draft, Dedupe::Once, None);
        }
        if matches!(
            text(&record["status"]),
            "rendered" | "submitted" | "acknowledged" | "completed"
        ) {
            let sources = self.sources();
            if let Ok(row) = sources.model.feed_session(worker)
                && row["kind"] != "orchestrator"
                && let Ok(truth) = self.observed_truth(row)
                && self.producer.lock().has_settlement(worker, &truth)
                && let Ok(mut inbox) = self.inbox()
            {
                let _ = self.settle(&mut inbox, row, &truth, false, true);
            }
        }
    }

    fn produce(
        &self,
        session: &str,
        draft: Value,
        dedupe: Dedupe,
        recipient: Option<&str>,
    ) -> MethodResult {
        self.publish_draft(&mut *self.inbox()?, session, draft, dedupe, recipient, true)
    }

    pub(super) fn publish_draft(
        &self,
        inbox: &mut Inbox,
        session: &str,
        mut draft: Value,
        dedupe: Dedupe,
        recipient: Option<&str>,
        announce: bool,
    ) -> MethodResult {
        let sources = self.sources();
        let model = &sources.model;
        let worker = match model.feed_session(session) {
            Ok(row) if row["kind"] != "orchestrator" => row,
            Ok(_) => return Ok(Value::Null),
            Err(e) if e.code == "SESSION_NOT_FOUND" => return Ok(Value::Null),
            Err(e) => return Err(e),
        };
        let subject = self.notification_subject(session)?;
        let origin = &subject["origin"];
        let cid = if let Some(cid) = recipient
            .or_else(|| subject["lease"]["controller"]["controllerId"].as_str())
            .or_else(|| origin["creatorControllerId"].as_str())
        {
            cid.to_owned()
        } else if let Some(parent) = worker["parentSessionId"].as_str()
            && let Some(binding) = model.feed_binding(parent, false)?
        {
            Agents::feed_controller(&binding)
        } else {
            return Ok(Value::Null);
        };
        if draft.get("workerId").is_none() {
            draft["workerId"] = json!(subject["subjectId"].as_str().unwrap_or(session));
        }
        for key in ["taskId", "waveId"] {
            if draft.get(key).is_none() {
                extend(&mut draft, origin, &[key]);
            }
            if draft[key].is_null() {
                remove(&mut draft, &[key]);
            }
        }
        let name = worker["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(session);
        draft["controllerId"] = json!(cid);
        draft["sessionId"] = json!(session);
        draft["summary"] = json!(Agents::feed_summary(&format!(
            "{name}: {}",
            text(&draft["summary"])
        )));
        let policy = inbox.policy(&cid);
        draft["wakeEligible"] = json!(
            policy["wake"] != "off"
                && (policy["wake"] == "all"
                    || draft["severity"] == "critical"
                    || matches!(
                        text(&draft["kind"]),
                        "settled" | "intervention" | "delivery" | "handoff"
                    )
                    || draft["kind"] == "attention" && draft["modal"] == true)
        );
        remove(&mut draft, &["modal"]);
        draft["createdAt"] = json!(self.now());
        let result = inbox
            .append(self.clock(), draft, dedupe)
            .map_err(store_error)?;
        if announce && result["outcome"] != "duplicate" {
            self.changed(inbox, &cid);
        }
        Ok(result)
    }

    /// Call after the coordination transaction is durable and Replay invalidated.
    pub fn append_worker_notification(&self, event: &Value, ack: &Value) -> MethodResult {
        self.serialized(|| {
            // Own the TS ObservedWorkerCoordinationService FIFO here, once,
            // before either callback. Replayed accepted acks are not new events.
            if !matches!(text(&ack["code"]), "accepted" | "superseded") {
                return Ok(Value::Null);
            }
            let Some(id) = event["eventId"].as_str() else {
                return Ok(Value::Null);
            };
            if !self.announced.lock().insert(id) {
                return Ok(Value::Null);
            }
            let result = self.worker_event(event);
            self.observe_attention(text(&event["workerId"]));
            result
        })
    }

    fn observe_attention(&self, id: &str) {
        if let Err(error) = self.sources_changed(id) {
            tracing::warn!(code=%error.code, subject=id, "Attention observation failed");
        }
    }

    fn worker_event(&self, event: &Value) -> MethodResult {
        let id = text(&event["workerId"]);
        let subject = self.notification_subject(id)?;
        let session = subject["resources"]["sessionId"].as_str().unwrap_or(id);
        let kind = match text(&event["kind"]) {
            "DECISION_REQUEST" => "intervention",
            "EXCEPTION" if event["interventionRequired"] == true => "intervention",
            "CHECKPOINT" if event["continuation"] == "awaiting-response" => "intervention",
            "RISK" => "risk",
            "PROGRESS" | "CHECKPOINT" => "progress",
            _ => return Ok(Value::Null),
        };
        let progress = kind == "progress";
        let mut refs = vec![event["eventId"].clone()];
        if let Some(key) = event.get("checkpointCorrelationId") {
            refs.push(key.clone())
        }
        let mut summary = text(&event["summary"]).to_owned();
        if let Some(action) = event["recommendedAction"].as_str() {
            summary.push_str(&format!("; {action}"));
        }
        let key = if progress {
            format!("progress:{session}")
        } else {
            format!("event:{}", text(&event["eventId"]))
        };
        let draft = json!({"kind":kind,"severity":if progress{"info"}else{text(&event["severity"])},
                "dedupeKey":key,"summary":summary,"refs":refs,"workerId":id,"taskId":event["taskId"],"waveId":event["waveId"]});
        self.produce(
            session,
            draft,
            if progress {
                Dedupe::Replace
            } else {
                Dedupe::Once
            },
            None,
        )
    }

    pub fn append_handoff_notifications(&self, result: &Value) -> Result<()> {
        self.serialized(|| {
            if result["committed"] == false {
                return Ok(());
            }
            let h = &result["handoff"];
            let published = self.publish_manifest(h);
            for member in rows(&h["manifest"]) {
                self.observe_attention(text(&member["workerId"]));
            }
            published
        })
    }

    fn publish_manifest(&self, h: &Value) -> Result<()> {
        for member in rows(&h["manifest"]) {
            let id = text(&member["workerId"]);
            let subject = self.notification_subject(id)?;
            let Some(session) = subject["resources"]["sessionId"].as_str() else {
                continue;
            };
            let draft = json!({"kind":"handoff","severity":"info","dedupeKey":format!("handoff:{}:{id}",text(&h["handoffId"])),
                    "summary":format!("handoff: {}",text(&h["directive"])),"refs":[h["handoffId"]],"workerId":id});
            self.produce(
                session,
                draft,
                Dedupe::Once,
                h["recipient"]["controllerId"].as_str(),
            )?;
        }
        Ok(())
    }
    pub fn append_budget_notification(&self, id: &str, budget: &Value) -> MethodResult {
        self.serialized(|| {
            let state = text(&budget["enforcement"]["state"]);
            let revision = num(&budget["revision"]);
            let version = format!("{revision}:{state}");
            if self.producer.lock().budgets.insert(id.to_owned(), version.clone()) == Some(version) || !matches!(state, "soft-pending" | "soft-notified") {
                return Ok(Value::Null);
            }
            self.produce(
                id,
                json!({"kind":"budget","severity":"warning","dedupeKey":format!("budget:soft:{id}:{revision}"),
                "summary":format!("budget {state} (revision {revision})")}),
                Dedupe::Once,
                None,
            )
        })
    }
    // Keep only the routing fields of active waits. The authoritative
    // record (including epoch and grants) is reread during reconciliation.
    pub(super) fn remember(&self, record: &Value) {
        let cid = text(&record["controllerId"]);
        let mut active = self.active.lock();
        if record["status"] != "armed" {
            active.shift_remove(cid);
            return;
        }
        let ids = std::iter::once(text(&record["actorSessionId"]).to_owned())
            .chain(
                rows(&record["statement"]["targets"])
                    .iter()
                    .map(|t| text(&t["sessionId"]).to_owned()),
            )
            .collect();
        active.insert(cid.to_owned(), ids);
    }

    pub fn sources_changed(&self, id: &str) -> Result<()> {
        self.serialized(|| {
            let affected: Vec<_> = self
                .active
                .lock()
                .iter()
                .filter(|(_, ids)| ids.contains(id))
                .map(|(cid, _)| cid.clone())
                .collect();
            let mut first_error = None;
            for cid in affected {
                match self.reconcile(&cid, None) {
                    Ok(_) => self.announce(&cid),
                    Err(e) => {
                        first_error.get_or_insert(e);
                    }
                }
            }
            first_error.map_or(Ok(()), Err)
        })
    }
}
