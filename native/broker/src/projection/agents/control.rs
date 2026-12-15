use super::*;

pub(super) struct Control {
    jobs: Rows,
    reconciliation: Value,
}

impl Agents {
    fn control(&self) -> Result<&Control> {
        cached(&self.control, || Control::load(self.root()))
    }
    pub(crate) fn job(&self, p: &Value) -> MethodResult {
        let id = text(&p["jobId"]);
        self.control()?
            .jobs
            .get(id)
            .cloned()
            .ok_or_else(|| RpcError::new("JOB_NOT_FOUND", format!("Unknown job {id}")))
    }
    pub(crate) fn jobs(&self, _: &Value) -> MethodResult {
        Ok(Value::Array(
            self.control()?.jobs.values().cloned().collect(),
        ))
    }
    pub(crate) fn reports(&self, _: &Value) -> MethodResult {
        Ok(Value::Array(
            self.control()?
                .jobs
                .values()
                .filter_map(|r| r.get("reportBack").cloned())
                .collect(),
        ))
    }
    pub(crate) fn reconciliation(&self, _: &Value) -> MethodResult {
        Ok(self.control()?.reconciliation.clone())
    }
    // Recovery interrupts every outstanding job before opening admission.
    // The budget ledger tracks admissions in this process only.
    pub(crate) fn queue(&self, _: &Value) -> MethodResult {
        let mut limits = json!({"schemaVersion":1});
        extend(
            &mut limits,
            &self.config()?["concurrency"],
            &[
                "maxConcurrentJobs",
                "maxConcurrentPerProvider",
                "maxConcurrentPerRepository",
            ],
        );
        let mut reply = json!({"limits":null,"admissionOpen":true,"reservations":[],"queued":[]});
        reply["limits"] = limits;
        Ok(reply)
    }
    pub(crate) fn budget(&self, _: &Value) -> MethodResult {
        let mut declaration = json!({"schemaVersion":1});
        extend(
            &mut declaration,
            &self.config()?["budget"],
            &[
                "maxJobs",
                "maxWallClockMs",
                "maxTotalTokens",
                "maxArtifactBytes",
            ],
        );
        let mut reply = json!({"declaration":null,"scopes":[]});
        reply["declaration"] = declaration;
        Ok(reply)
    }
}

impl Control {
    fn load(root: &Path) -> Result<Self> {
        let mut jobs = Rows::new();
        let mut seen = HashSet::new();
        records::replay(&root.join("control-plane/jobs.jsonl"), "job", |row, n| {
            let event = text(&row["eventId"]);
            if !seen.insert(event.to_owned()) {
                return Err(RpcError::new(
                    "DUPLICATE_EVENT_ID",
                    format!("Duplicate persistence event {event} at line {n}"),
                ));
            }
            let state = &row["state"];
            jobs.insert(
                text(&state["record"]["id"]).to_owned(),
                select(state, &["record", "usage", "reportBack"]),
            );
            Ok(())
        })?;
        let at = now();
        let timestamp = iso(at);
        let mut findings = Vec::new();
        let mut referenced = HashSet::new();
        for (id, job) in &mut jobs {
            let record = &mut job["record"];
            if record["lifecycle"]["status"] == "settled" {
                for artifact in array(&record["lifecycle"]["result"]["artifacts"]) {
                    referenced.insert(text(&artifact["id"]).to_owned());
                }
                continue;
            }
            if record["lifecycle"]["status"] != "interrupted" {
                record["lifecycle"] = json!({"status":"interrupted","interruptedAt":timestamp,
                    "reason":"Broker restarted; previous runtime ownership is unverifiable and explicit recovery is required"});
                record["updatedAt"] = json!(timestamp);
            }
            findings.push(finding("unverifiable-in-flight-job",id,format!("Job {id} was interrupted with no runtime able to vouch for it"),true,
                "Inspect the job and its repository, then explicitly resubmit or abandon it. Cyberdeck will not retry it automatically."));
        }
        for row in store::LeaseStore::new(root).load().map_err(store_error)? {
            let lease = &row["lease"];
            if lease["state"] != "held" || lease.get("expiresAt").is_some_and(|v| millis(v) <= at) {
                continue;
            }
            let id = text(&lease["leaseId"]);
            findings.push(finding("orphaned-lease",id,format!("Lease {id} on {} is held by unverifiable owner {}",text(&row["canonicalKey"]),text(&row["ownerKey"])),true,
                "Inspect the worktree and owner job; then explicitly resolve the orphan. Cyberdeck performs no Git cleanup."));
        }
        for report in jobs.values().filter_map(|job| job.get("reportBack")) {
            if report["state"] == "delivered" {
                continue;
            }
            let id = text(&report["jobId"]);
            findings.push(finding("pending-report-back",id,format!("Report-back for job {id} is {} after {} attempt(s)",text(&report["state"]),num(&report["attempts"])),false,
                "The parent must acknowledge the existing handoff; reconciliation never re-delivers or self-acknowledges it."));
        }
        for id in artifact_ids(root)? {
            if !referenced.contains(&id) {
                findings.push(finding("orphaned-artifact",&id,format!("Stored artifact {id} is referenced by no known job result"),true,
                    "Inspect the artifact before removing it; Cyberdeck performs no destructive artifact cleanup."));
            }
        }
        let reconciliation =
            json!({"reconciledAt":timestamp,"findings":findings,"quarantinedJobIds":[]});
        Ok(Self {
            jobs,
            reconciliation,
        })
    }
}
fn artifact_ids(root: &Path) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    match std::fs::read_dir(root.join("artifacts/metadata")) {
        Ok(entries) => {
            for item in entries {
                let name = item.map_err(internal)?.file_name();
                if let Some(id) = name
                    .to_str()
                    .and_then(|s| s.strip_suffix(".json"))
                    .filter(|id| records::uuid(id))
                {
                    ids.push(id.to_owned())
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(internal(e)),
    }
    ids.sort_by(|a, b| jsjson::locale_compare(a, b));
    Ok(ids)
}
fn finding(kind: &str, id: &str, detail: String, operator: bool, action: &str) -> Value {
    json!({"kind":kind,"subject":id,"detail":detail,"operatorActionRequired":operator,"suggestedAction":action,"destructive":false})
}
