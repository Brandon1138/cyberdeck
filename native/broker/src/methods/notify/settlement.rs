use super::*;
use std::collections::BTreeSet;

#[derive(Default)]
pub(super) struct State {
    started: bool,
    targets: HashMap<String, BTreeSet<u64>>,
    instructions: indexmap::IndexMap<String, String>,
    truths: HashMap<String, Value>,
    pub(super) budgets: HashMap<String, String>,
}

impl State {
    fn targets(&mut self, worker: &str) -> &mut BTreeSet<u64> {
        self.targets
            .entry(worker.to_owned())
            .or_insert_with(|| BTreeSet::from([1]))
    }
    pub(super) fn has_settlement(&mut self, worker: &str, truth: &Value) -> bool {
        self.targets(worker)
            .first()
            .is_some_and(|&turn| turn <= num(&truth["completedTurns"]))
    }
    pub(super) fn observe(&mut self, row: &Value) -> Option<bool> {
        if !self.started {
            return None;
        }
        if let Some(turn) = row["expectedTurn"].as_u64()
            && (row["status"] == "rendered" || instructions::reached(text(&row["status"])))
        {
            self.targets(text(&row["targetSessionId"])).insert(turn);
        }
        let id = text(&row["id"]);
        let prior = self.instructions.shift_remove(id);
        let state = format!("{}:{}", text(&row["status"]), text(&row["holdReason"]));
        let changed = prior.as_ref() != Some(&state);
        self.instructions.insert(id.to_owned(), state);
        if self.instructions.len() > 4096 {
            self.instructions.shift_remove_index(0);
        }
        Some(changed)
    }
}

impl Feed {
    pub(super) fn observed_truth(&self, worker: &Value) -> MethodResult {
        if let Some(t) = self.runtime.worker_truth(text(&worker["id"])) {
            return Ok(t);
        }
        self.sources().model.feed_truth(worker)
    }
    pub(super) fn catch_up(&self, inbox: &mut Inbox) -> Result<()> {
        let mut state = State {
            started: true,
            ..State::default()
        };
        for row in InstructionStore::new(self.root())
            .list(None)
            .map_err(internal)?
        {
            state.observe(&row);
        }
        *self.producer.lock() = state;
        for worker in self.sources().model.feed_workers()? {
            let truth = self.observed_truth(worker)?;
            self.settle(inbox, worker, &truth, truth["terminal"] == true, false)?;
            self.producer
                .lock()
                .truths
                .insert(text(&worker["id"]).to_owned(), truth);
        }
        Ok(())
    }
    pub(super) fn settle(
        &self,
        inbox: &mut Inbox,
        worker: &Value,
        truth: &Value,
        terminal: bool,
        announce: bool,
    ) -> Result<()> {
        let id = text(&worker["id"]);
        let done = num(&truth["completedTurns"]);
        let mut summary = format!("{}: {}", text(&truth["state"]), text(&truth["detail"]));
        if let Some(reason) = truth["providerLimit"]["reason"].as_str() {
            summary.push_str(&format!("; {reason}"));
        }
        let mut refs = vec![];
        if worker["profile"] == "scout" {
            refs.push("profile:scout");
            summary.push_str("; scout");
            if let Some(report) = worker["scout"]["reportState"].as_str() {
                summary.push_str(&format!(" {report}"));
            }
        }
        let targets = self.producer.lock().targets(id).clone();
        for &turn in targets.range(..=done) {
            let row = json!({"kind":"settled","completionTarget":turn,"severity":"info","dedupeKey":format!("settled:{id}:{turn}"),
                "summary":format!("turn {turn} settled; {summary}"),"refs":refs});
            let result = self.publish_draft(inbox, id, row, Dedupe::Once, None, announce)?;
            if !result.is_null() {
                self.producer.lock().targets(id).remove(&turn);
            }
        }
        if terminal {
            let warning = matches!(
                text(&truth["state"]),
                "failed" | "errored" | "provider-limit"
            );
            let mut row = json!({"kind":"settled","severity":if warning{"warning"}else{"info"},
                "dedupeKey":format!("settled:{id}:terminal"),"summary":summary,"refs":refs});
            if let Some(&next) = targets.iter().find(|&&t| t > done) {
                row["completionTarget"] = json!(next);
            }
            self.publish_draft(inbox, id, row, Dedupe::Once, None, announce)?;
        }
        Ok(())
    }

    /// The caller captures truth when the registry emits the edge, including
    /// short-lived modal or stalled states. Recovery only restores settlements.
    pub fn session_updated(&self, id: &str, truth: &Value) -> Result<()> {
        let outcome = self.serialized(|| {
            let sources = self.sources();
            if let Ok(worker) = sources.model.feed_session(id)
                && worker["kind"] != "orchestrator"
            {
                let prior = self.producer.lock().truths.get(id).cloned().unwrap_or_default();
                let terminal = truth["terminal"] == true && prior["terminal"] != true;
                // A stream chunk without a newly completed target needs no inbox I/O.
                if terminal || self.producer.lock().has_settlement(id, truth) {
                    self.settle(&mut self.inbox()?, worker, truth, terminal, true)?;
                }
                if truth["state"] == "blocked-modal" && prior["state"] != "blocked-modal" {
                    let fingerprint = truth["modal"]["fingerprint"].as_str().unwrap_or("unknown");
                    let mut summary = text(&truth["detail"]).to_owned();
                    if let Some(kind) = truth["modal"]["kind"].as_str() {
                        summary.push_str(&format!("; {kind}"));
                    }
                    let row = json!({"kind":"attention","severity":"warning","modal":true,
                        "dedupeKey":format!("attention:modal:{id}:{fingerprint}"),"summary":summary,"refs":[fingerprint]});
                    self.publish_draft(&mut self.inbox()?, id, row, Dedupe::Once, None, true)?;
                }
                let seconds = num(&truth["stalledForSeconds"]);
                if truth["state"] == "stalled" && (prior["state"] != "stalled" || seconds / 300 > num(&prior["stalledForSeconds"]) / 300) {
                    let row = json!({"kind":"attention","severity":"warning","dedupeKey":format!("attention:{id}"),
                        "summary":format!("{}; stalled {seconds}s",text(&truth["detail"]))});
                    self.publish_draft(&mut self.inbox()?, id, row, Dedupe::Replace, None, true)?;
                }
                self.producer.lock().truths.insert(id.to_owned(), truth.clone());
            }
            if let Some(binding) = sources.model.feed_binding(id, false)? {
                let cid = Agents::feed_controller(&binding);
                if records::get(self.root(), &cid).map_err(store_error)?.is_none() {
                    if truth["state"] == "working" {
                        self.withdraw_legacy(&cid, id)?;
                    }
                    self.announce(&cid);
                }
            }
            self.sources_changed(id)
        });
        // A failed settlement append must not suppress a registry update.
        if self.updates.receiver_count() > 0 {
            let _ = self.updates.send(Arc::from(id));
        }
        outcome
    }
}
