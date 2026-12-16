//! An operator receipt proves only retirement of this exact launch. It never resumes it.
use super::*;
use crate::{
    providers::codex,
    runtime::{contract::Task, retirement},
};
use sha2::{Digest, Sha256};

struct EmptyDaemon;
impl retirement::LoadedThreadProbe for EmptyDaemon {
    fn daemon_empty<'a>(&'a self, path: &'a Path) -> Task<'a, bool> {
        Box::pin(async move { Ok(codex::codex_daemon_has_no_loaded_threads(path, None).await) })
    }
}
pub fn probe(record: &Value) -> MethodResult {
    let source = std::env::var_os("CODEX_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::home_dir().map(|p| p.join(".codex")))
        .ok_or_else(|| code("STRIGOI_LEGACY_PROBE_UNAVAILABLE"))?;
    let home = codex::orchestrator_home::CodexOrchestratorHome::new(&source).map_err(internal)?;
    tokio::runtime::Handle::try_current()
        .map_err(|_| code("STRIGOI_LEGACY_PROBE_UNAVAILABLE"))?
        .block_on(retirement::probe_legacy_codex_retirement(
            record,
            &home.directory,
            &EmptyDaemon,
        ))
        .map_err(|e| RpcError::new(e.code, e.message))
}
fn digest(v: &Value) -> Result<String> {
    Ok(hex::encode(Sha256::digest(
        jsjson::stringify(v).map_err(internal)?,
    )))
}
fn fingerprint(r: &Value) -> Result<String> {
    digest(
        &json!({"id":r["id"],"generation":r["generation"],"pid":r["pid"],"createdAt":r["createdAt"],
        "executor":r["executor"],"provider":r["provider"],"kind":r["kind"],
        "codexActorMarker":r["codexActorMarker"],"launchRecord":r["launchRecord"]}),
    )
}
pub(super) fn matches(state: &Value, record: &Value) -> Result<bool> {
    if !retirement::is_legacy_host_pty(record) {
        return Ok(false);
    }
    let hash = fingerprint(record)?;
    for row in array(&state["legacyRetirements"]) {
        let r = &row["request"];
        if r["sessionId"] == record["id"]
            && r["generation"] == record["generation"]
            && r["pid"] == record["pid"]
            && r["recordSha256"] == hash
            && row["requestHash"] == digest(r)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}
impl Control {
    fn candidate(&self) -> Result<(Value, Value)> {
        let state = self.read()?;
        let t = &state["transition"];
        if t["successor"].is_null()
            || t["successor"] != identity(&state)
            || !matches!(text(&t["phase"]), "committed" | "adopting" | "reconciling")
        {
            return Err(code("STRIGOI_LEGACY_TARGET_REQUIRED"));
        }
        let id = text(&t["successor"]["sessionId"]);
        let r = self.record(id)?.ok_or_else(|| {
            RpcError::new("SESSION_NOT_FOUND", format!("Session {id} was not found"))
        })?;
        if !retirement::is_legacy_host_pty(&r)
            || r["generation"] != state["activeGeneration"]
            || self.runtime.owns(id)
        {
            return Err(code("STRIGOI_LEGACY_RUNTIME_NOT_RECONCILABLE"));
        }
        Ok((state, r))
    }
    fn proof(&self, s: &Value, r: &Value) -> MethodResult {
        let proof = self.runtime.legacy_probe(s, r)?;
        params::proof(&proof)
    }
    pub(super) fn legacy(&self) -> MethodResult {
        let (s, r) = self.candidate()?;
        let proof = self.proof(&s, &r)?;
        Ok(
            json!({"sessionId":r["id"],"generation":r["generation"],"pid":r["pid"],"transitionId":s["transition"]["id"],
           "expectedRevision":s["revision"],"recordSha256":fingerprint(&r)?,"desired":s["desired"],"proof":proof,
           "requiresOperatorProvenanceConfirmation":true}),
        )
    }
    pub(super) fn confirm_legacy(&self, p: &Value) -> MethodResult {
        let hash = digest(p)?;
        let mutation = format!("legacy-retirement:{}", text(&p["mutationId"]));
        let validate = |s: &Value, r: &Value| -> Result<()> {
            if s["desired"] != "suspended" {
                return Err(code("STRIGOI_LEGACY_REQUIRES_SUSPENSION"));
            }
            if s["revision"] != p["expectedRevision"]
                || s["transition"]["id"] != p["transitionId"]
                || r["id"] != p["sessionId"]
                || r["generation"] != p["generation"]
                || r["pid"] != p["pid"]
                || p["recordSha256"] != fingerprint(r)?
            {
                return Err(code("STRIGOI_STALE_LEGACY_EVIDENCE"));
            }
            Ok(())
        };
        let replay = || -> Result<Option<Value>> {
            let state = self.read()?;
            if let Some(row) = array(&state["legacyRetirements"])
                .iter()
                .find(|r| r["request"]["mutationId"] == p["mutationId"])
            {
                if row["requestHash"] != hash {
                    return Err(code("STRIGOI_MUTATION_CONFLICT"));
                }
                self.store
                    .confirm_mutation(&mutation)
                    .map_err(store_error)?;
                return Ok(Some(row.clone()));
            }
            Ok(None)
        };
        if let Some(row) = self.store.with_authority(replay)? {
            return Ok(row);
        }
        let (s, r) = self.candidate()?;
        validate(&s, &r)?;
        // The daemon may take seconds. Never keep binding authority during a probe.
        let proof = self.proof(&s, &r)?;
        if proof["homeDirectory"] != p["managedHome"] {
            return Err(code("STRIGOI_LEGACY_MANAGED_HOME_MISMATCH"));
        }
        self.store.with_authority(|| {
            if let Some(row) = replay()? {
                return Ok(row);
            }
            let (mut next, r) = self.candidate()?;
            validate(&next, &r)?;
            let receipt = json!({"request":p,"requestHash":hash,"proof":proof,"contract":"operator-audited-node-pty-setsid"});
            let revision = next["revision"].as_u64().expect("validated revision");
            next["revision"] = (revision + 1).into();
            next["updatedAt"] = proof["observedAt"].clone();
            append(&mut next, "legacyRetirements", receipt.clone());
            self.store.compare_and_swap(revision, &mutation, &next).map_err(store_error)?;
            Ok(receipt)
        })
    }
}
