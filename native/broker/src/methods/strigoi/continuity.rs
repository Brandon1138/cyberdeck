use super::*;
use crate::store::strigoi::{recovery_checkpoint, references};
use sha2::{Digest, Sha256};

fn digest(v: &Value) -> Result<String> {
    Ok(hex::encode(Sha256::digest(
        jsjson::stringify(v).map_err(internal)?,
    )))
}
fn coverage(state: &Value, adoption: &Value) -> MethodResult {
    references(state)
        .find(|r| {
            r["sha256"] == adoption["packetHash"] && r["coverageId"] == adoption["coverageId"]
        })
        .cloned()
        .ok_or_else(|| internal("STRIGOI_UNKNOWN_COVERAGE"))
}

impl Control {
    fn replay(&self, state: &Value, id: &str, hash: &str) -> Result<Option<Value>> {
        if blank(id) {
            return Err(internal("STRIGOI_INVALID_MUTATION"));
        }
        let Some(receipt) = array(&state["continuityReceipts"])
            .iter()
            .find(|r| r["mutationId"] == id)
        else {
            return Ok(None);
        };
        if receipt["requestHash"] != hash {
            return Err(internal("STRIGOI_MUTATION_CONFLICT"));
        }
        self.store.confirm_mutation(id).map_err(store_error)?;
        Ok(Some(receipt["packet"].clone()))
    }
    fn authorized(&self, who: &Value, recovery: bool) -> MethodResult {
        let (state, _, _) = self.actor(text(&who["sessionId"]), Some(who))?;
        if !recovery && state["hold"]["code"] == "continuity-evidence-unavailable" {
            return Err(internal("STRIGOI_EVIDENCE_UNAVAILABLE"));
        }
        Ok(state)
    }
    pub(super) fn checkpoint(
        &self,
        who: &Value,
        controller: &str,
        p: &Value,
        id: &str,
    ) -> MethodResult {
        let refs = &p["sources"];
        let hash = digest(&json!({"identity":who,"prose":p["prose"],"refs":refs}))?;
        let prior = self
            .store
            .with_authority(|| self.replay(&self.authorized(who, false)?, id, &hash))?;
        if let Some(packet) = prior {
            return Ok(packet);
        }
        let sources = self
            .store
            .capture_sources(Some(controller))
            .map_err(store_error)?;
        for r in array(refs) {
            if !sources.iter().any(|s| {
                s["kind"] == r["kind"]
                    && s["id"] == r["id"]
                    && s["revision"] == r["revision"]
                    && (r.get("sha256").is_none() || r["sha256"] == s["sha256"])
            }) {
                return Err(internal("STRIGOI_UNKNOWN_SOURCE"));
            }
        }
        let packet = self
            .store
            .write_packet(who, text(&p["prose"]), &sources)
            .map_err(store_error)?;
        self.store.with_authority(|| {
            let mut state = self.authorized(who, false)?;
            if let Some(prior) = self.replay(&state, id, &hash)? {
                return Ok(prior);
            }
            state["latestPacket"] = packet.clone();
            append(
                &mut state,
                "continuityReceipts",
                json!({"mutationId":id,"requestHash":hash,"packet":packet}),
            );
            self.save(state, id)?;
            Ok(packet)
        })
    }
    pub(super) fn acknowledge(&self, who: Value, p: &Value, id: &str) -> Result<()> {
        let mut adoption = json!({"identity":who,"packetHash":p["packetHash"],"coverageId":p["coverageId"],
            "handledSourceIds":p["handledSourceIds"],"account":p["account"]});
        if let Some(r) = p.get("recovery") {
            adoption["recovery"] = r.clone()
        }
        let hash = digest(&adoption)?;
        let initial = self.store.with_authority(|| {
            let state = self.authorized(&who, true)?;
            if self.replay(&state, id, &hash)?.is_some() {
                return Ok(None);
            }
            coverage(&state, &adoption).map(Some)
        })?;
        let Some(initial) = initial else {
            return Ok(());
        };
        // Observe outside the authority lock and before potentially slow archive I/O.
        // The RPC can never supply a provider turn ID or attest its own completion.
        let foreground = self.begin_foreground(&who, id);
        let mut captured = HashSet::new();
        self.store
            .visit_packet(&initial, |_, sources| {
                for row in array(&sources) {
                    captured.insert(text(&row["coverageSourceId"]).to_owned());
                }
                Ok(())
            })
            .map_err(store_error)?;
        if array(&adoption["handledSourceIds"])
            .iter()
            .any(|id| !captured.contains(text(id)))
        {
            return Err(internal("STRIGOI_UNKNOWN_HANDLED_SOURCE"));
        }
        self.store.with_authority(|| {
            let mut state = self.authorized(&who, true)?;
            if self.replay(&state, id, &hash)?.is_some() {
                return Ok(());
            }
            let packet = coverage(&state, &adoption)?;
            if let Some(base) = adoption["recovery"]["baseMutationId"].as_str() {
                recovery_checkpoint(&state, Some(base)).map_err(store_error)?;
            }
            if packet != initial {
                return Err(internal("STRIGOI_UNKNOWN_COVERAGE"));
            }
            if let Some(proof) = foreground
                && state["desired"] == "enabled"
                && state["transition"]["phase"] == "adopting"
                && state["transition"]["reason"] == "runtime-recovery"
                && state["transition"]["successor"] == who
                && state["transition"]["packet"] == packet
                && state["transition"].get("adoptionTurn").is_none()
            {
                state["transition"]["foregroundAdoption"] = proof;
            }
            append(
                &mut state,
                "continuityReceipts",
                json!({"mutationId":id,"requestHash":hash,"packet":packet,"adoption":adoption}),
            );
            self.save(state, id)?;
            Ok(())
        })
    }
}
