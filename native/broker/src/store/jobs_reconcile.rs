//! Reconciliation observes the recovered state, never replays over a fresh
//! append. This matters when an unterminated tail preceded that append.
use super::*;
use crate::store::{artifacts::ArtifactStore, control_leases::WorktreeLeaseManager};
use indexmap::IndexSet;

impl JobControlPlane {
    pub fn reconcile(
        &mut self,
        leases: &mut WorktreeLeaseManager,
        artifacts: &ArtifactStore,
        claimed: &IndexSet<String>,
    ) -> Result<Value> {
        let mut findings = Vec::new();
        let mut quarantined = Vec::new();
        let mut referenced = HashSet::new();
        // Quarantine can pump the queue. Capture the original statuses and
        // references first, without cloning retained results or report-backs.
        let mut unverified = Vec::new();
        for (id, job) in &self.jobs {
            let lifecycle = &job["record"]["lifecycle"];
            let status = string(lifecycle, "status")?;
            if status == "settled" {
                for artifact in crate::store::list(&lifecycle["result"], "artifacts") {
                    referenced.insert(string(artifact, "id")?.to_owned());
                }
            } else if status == "interrupted" || !claimed.contains(id) {
                unverified.push((id.clone(), status.to_owned()));
            }
        }
        for (id, status) in &unverified {
            if status != "interrupted"
                && self.quarantine(
                    id,
                    "Reconciliation could not verify a supervised runtime for this in-flight job",
                )?
            {
                quarantined.push(id);
            }
            findings.push(finding("unverifiable-in-flight-job",id,format!("Job {id} was {status} with no runtime able to vouch for it"),true,
                "Inspect the job and its repository, then explicitly resubmit or abandon it. Cyberdeck will not retry it automatically."));
        }
        for id in claimed {
            if !self.jobs.contains_key(id) {
                findings.push(finding("orphaned-runtime",id,format!("A supervised runtime claims job {id}, which the control plane has no record of"),true,
                    "Inspect and stop the runtime manually; Cyberdeck refuses to kill a process it cannot correlate."));
            }
        }
        for orphan in leases.recover()? {
            let id = string(&orphan, "leaseId")?;
            findings.push(finding(
                "orphaned-lease",
                id,
                format!(
                    "Lease {id} on {} is held by unverifiable owner {}",
                    string(&orphan, "canonicalKey")?,
                    string(&orphan, "ownerKey")?
                ),
                true,
                string(&orphan, "guidance")?,
            ));
        }
        for rb in self.jobs.values().filter_map(|j| j.get("reportBack")) {
            if rb["state"] == "delivered" {
                continue;
            }
            let id = string(rb, "jobId")?;
            findings.push(finding("pending-report-back",id,format!("Report-back for job {id} is {} after {} attempt(s)",string(rb,"state")?,crate::store::number(rb,"attempts")),false,
                "The parent must acknowledge the existing handoff; reconciliation never re-delivers or self-acknowledges it."));
        }
        for id in artifacts.list_ids()? {
            if !referenced.contains(id.as_str()) {
                findings.push(finding("orphaned-artifact",&id,format!("Stored artifact {id} is referenced by no known job result"),true,
                    "Inspect the artifact before removing it; Cyberdeck performs no destructive artifact cleanup."));
            }
        }
        Ok(
            json!({"reconciledAt":self.sources.now(),"findings":findings,"quarantinedJobIds":quarantined}),
        )
    }
}

fn finding(kind: &str, id: &str, detail: String, operator: bool, action: &str) -> Value {
    json!({"kind":kind,"subject":id,"detail":detail,"operatorActionRequired":operator,"suggestedAction":action,"destructive":false})
}
