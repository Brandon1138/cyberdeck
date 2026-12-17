use super::{
    lifecycle::{Next, Step, at},
    *,
};
use crate::store::{jobs::iso, orchestrator_grants::launch_grant};
use std::{io::Read, os::unix::fs::OpenOptionsExt};

pub(super) const DELAYS: [i64; 3] = [1000, 5000, 30000];
fn permanent(kind: &str) -> bool {
    [
        "AUTH",
        "CREDENTIAL",
        "LOGIN",
        "PERMISSION",
        "APPROVAL",
        "UNSUPPORTED",
        "NOT_REGISTERED",
        "INVALID",
        "ENOENT",
        "EACCES",
        "CONFIG",
        "SELECTION",
    ]
    .iter()
    .any(|k| kind.contains(k))
}

fn prompt(s: &Value, path: &Path) -> Result<String> {
    let t = &s["transition"];
    let pointers = json!({"packet":t.get("packet").unwrap_or(&s["latestPacket"]),"transitionId":t["id"],"predecessor":t["predecessor"],"successor":t["successor"]});
    let base = include_str!("resident.txt").trim_end().replace(
        "{{POINTERS}}",
        &jsjson::stringify(&pointers).map_err(internal)?,
    );
    let skill = (|| -> std::io::Result<String> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > 65536 {
            return Err(std::io::Error::other(
                "Expected a regular skill file no larger than 64 KiB",
            ));
        }
        let mut bytes = Vec::new();
        file.take(65537).read_to_end(&mut bytes)?;
        if bytes.len() > 65536 {
            return Err(std::io::Error::other("Skill exceeds 64 KiB"));
        }
        let data = String::from_utf8(bytes).map_err(|_| {
            std::io::Error::other("The encoded data was not valid for encoding utf-8")
        })?;
        if blank(&data) {
            return Err(std::io::Error::other("Skill is empty"));
        }
        Ok(data)
    })();
    let path = path.display();
    Ok(match skill {
        Ok(data) => format!(
            "{base}\n\nResident skill: Alfred\nSource: {path}\n\n{data}\nEnd resident skill: Alfred."
        ),
        Err(e) => {
            let detail = match e.kind() {
                std::io::ErrorKind::NotFound => {
                    format!("ENOENT: no such file or directory, open '{path}'")
                }
                std::io::ErrorKind::PermissionDenied => {
                    format!("EACCES: permission denied, open '{path}'")
                }
                _ => e.to_string(),
            };
            format!(
                "{base}\n\nSTRIGOI_ALFRED_UNAVAILABLE: {path}: {detail}\nThe Alfred skill was not loaded. Continue with the resident instructions above; report this limitation when relevant. Do not claim the skill is active."
            )
        }
    })
}
impl Control {
    pub(super) fn passive(&self, s: &Value, epoch: u64) -> Step {
        if s.get("hold").is_some() {
            return Ok(Next::Idle);
        }
        let t = &s["transition"];
        let due = at(&t["nextAttemptAt"]);
        if due > self.now() {
            return Ok(Next::By(due));
        }
        let attempts = num(&t["attempts"]);
        if attempts >= 3 {
            return self.passive_hold(
                s,
                epoch,
                "launch-retries-exhausted",
                "Three passive launch attempts failed; explicit resume starts a new episode.",
            );
        }
        if num(&s["incarnation"]) > 0 {
            return self.passive_hold(
                s,
                epoch,
                "continuity-required",
                "A previous incarnation requires the succession facility.",
            );
        }
        let id = self.env.uuid();
        let transition = t
            .get("id")
            .cloned()
            .unwrap_or_else(|| self.env.uuid().into());
        if !matches!(
            self.update(s, epoch, |n| {
                n["transition"] = json!({"id":transition,"expectedIncarnation":s["incarnation"],"reason":"passive-start","phase":"launching","attempts":attempts+1,
                "successor":{"sessionId":id,"incarnation":1,"generation":1}});
                append(n, "retainedSessionIds", id.clone().into());
            })?,
            Next::Again
        ) {
            return Ok(Next::Idle);
        }
        let reserved = self.read()?;
        if reserved["transition"]["successor"]["sessionId"] != id {
            return Ok(Next::Idle);
        }
        self.launch(&reserved, epoch, false)
    }
    pub(super) fn launch(&self, s: &Value, epoch: u64, renewal: bool) -> Step {
        let t = &s["transition"];
        let reg = self.registry()?;
        let who = &t["successor"];
        let id = &who["sessionId"];
        let prepared = reg
            .prepare_resident(&s["selection"])
            .and_then(|mut request| {
                request["providerInstructions"] = format!(
                    "{}\n\n{}",
                    text(&request["providerInstructions"]),
                    prompt(s, &self.runtime.alfred_skill_path())?
                )
                .into();
                if !self.permits(epoch) {
                    return Err(code("STRIGOI_LAUNCH_CANCELLED"));
                }
                Ok(request)
            });
        let request = match prepared {
            Ok(request) => request,
            Err(err) => return self.launch_failed(s, epoch, renewal, &err),
        };
        let check = |current: &Value| {
            let now = &current["transition"];
            if !self.permits(epoch)
                || current["desired"] != "enabled"
                || current.get("hold").is_some()
                || now["id"] != t["id"]
                || now["phase"] != "launching"
                || now["successor"]["sessionId"] != *id
                || (current.get("activeBinding").is_some()
                    && (now["retirementConfirmedAt"].is_null()
                        || now["predecessor"] != identity(current)))
            {
                return Err(code("STRIGOI_RESERVATION_UNAUTHORIZED"));
            }
            Ok(())
        };
        let record = |generation| {
            self.store.with_authority(|| {
                let mut current = self.read()?;
                check(&current)?;
                current["transition"]["successor"]["generation"] = json!(generation);
                self.commit_phase(current, renewal).map(drop)
            })
        };
        let activate = |apply: &mut dyn FnMut() -> Result<()>| {
            self.store.with_authority(|| {
                check(&self.read()?)?;
                if renewal {
                    let old = &t["predecessor"];
                    if reg
                        .get(text(&old["sessionId"]))?
                        .is_none_or(|r| r["generation"] != old["generation"])
                    {
                        return Err(code("STRIGOI_STALE_INCARNATION"));
                    }
                }
                apply()
            })
        };
        // A start error alone cannot prove that the process was never created.
        let _ = reg.start(
            request,
            LaunchReservation {
                session_id: text(id).into(),
                transition_id: text(&t["id"]).into(),
            },
            &record,
            &activate,
        );
        let fresh = self.read()?;
        if fresh["transition"]["id"] != t["id"]
            || fresh["transition"]["successor"]["sessionId"] != *id
        {
            return Ok(Next::Idle);
        }
        self.resolve_launch(&fresh, epoch, renewal)
    }
    pub(super) fn resolve_launch(&self, s: &Value, epoch: u64, renewal: bool) -> Step {
        let t = &s["transition"];
        let who = &t["successor"];
        let reg = self.registry()?;
        let reservation = LaunchReservation {
            session_id: text(&who["sessionId"]).into(),
            transition_id: text(&t["id"]).into(),
        };
        let outcome = || reg.launch_outcome(&reservation, num(&who["generation"]));
        let unresolved = || {
            if renewal {
                self.hold(
                    s,
                    epoch,
                    "launch-ownership-unresolved",
                    "Assigned launch has no matching owned execution or proven failure.",
                )
            } else if s["desired"] == "enabled" {
                self.passive_hold(s, epoch, "launch-ownership-unresolved", "Launch outcome has no matching owned execution or proven failure; do not start another process.")
            } else {
                Ok(Next::Idle)
            }
        };
        match outcome() {
            LaunchOutcome::Failed(e) => {
                return self.launch_failed(s, epoch, renewal, &RpcError::new(e.code, e.message));
            }
            LaunchOutcome::Unresolved if reg.retired(who)? => {
                return self.launch_failed(
                    s,
                    epoch,
                    renewal,
                    &code("STRIGOI_RESERVED_RUNTIME_RETIRED"),
                );
            }
            LaunchOutcome::Unresolved => return unresolved(),
            LaunchOutcome::Owned(_) => {}
        }
        if !self.permits(epoch) || s["desired"] != "enabled" {
            self.runtime.stop_owned(s)?;
            if !renewal && let LaunchOutcome::Failed(e) = outcome() {
                return self.launch_failed(s, epoch, false, &RpcError::new(e.code, e.message));
            }
            return Ok(Next::Idle);
        }
        self.admission.freeze(who);
        let activation = self.store.with_authority(|| {
            let mut n = self.read()?;
            if n["transition"]["id"] != t["id"]
                || n["transition"]["phase"] != "launching"
                || n["transition"]["successor"] != *who
                || n.get("activeBinding").is_some() != renewal
                || (renewal && (n["transition"]["retirementConfirmedAt"].is_null() || n["transition"]["predecessor"] != identity(&n)))
                || n.get("hold").is_some() && n["hold"]["code"] != "launch-ownership-unresolved"
            {
                return Ok(None);
            }
            let fresh = outcome();
            // The final launch check is under binding authority. Preserve a proven
            // passive failure even if suspend raced this check.
            if !self.permits(epoch) || n["desired"] != "enabled" {
                return Ok((!renewal && matches!(fresh, LaunchOutcome::Failed(_))).then_some(fresh));
            }
            let r = match fresh {
                LaunchOutcome::Owned(r) if r["id"] == who["sessionId"] && r["generation"] == who["generation"] => r,
                other => {
                    if renewal {
                        n["hold"] = json!({"code":"launch-ownership-unresolved",
                            "detail":"Execution changed before activation.","sourceIds":[who["sessionId"]]});
                        self.commit_phase(n, true)?;
                    }
                    return Ok(Some(other));
                }
            };
            let now = self.env.now();
            remove(&mut n, "hold");
            let resident = json!({"name":"strigoi","incarnation":who["incarnation"]});
            if renewal {
                let b = &mut n["activeBinding"];
                // The successor may run a different model or effort than its predecessor
                // (latest-astra, or a selection changed while active), so the binding records
                // what this launch actually used.
                for key in ["model", "effort"] {
                    remove(b, key);
                    if let Some(value) = r.get(key) {
                        b[key] = value.clone()
                    }
                }
                b["sessionId"] = r["id"].clone();
                b["updatedAt"] = now.into();
                b["grant"]["subjectSessionId"] = r["id"].clone();
                b["resident"] = resident;
                n["latestPacket"] = t["packet"].clone();
                self.phase(&mut n, "committed");
            } else {
                let scope = json!({"kind":"fleet"});
                let mut b = json!({"key":"resident:strigoi","kind":"resident","sessionId":r["id"],"provider":r["provider"],"cwd":r["cwd"],"sandbox":r["sandbox"],"scope":scope});
                for key in ["model", "effort"] {
                    if let Some(value) = r.get(key) {
                        b[key] = value.clone()
                    }
                }
                b["grant"] = launch_grant(text(&r["id"]), &scope, None);
                b["createdAt"] = json!(now);
                b["updatedAt"] = json!(now);
                b["resident"] = resident;
                n["activeBinding"] = b;
                n["transition"]["phase"] = "complete".into();
                if reg.modal_open(who)? {
                    n["hold"] = json!({"code":"provider-permission-modal","detail":"Provider requires operator input; no automatic answer or model turn.","sourceIds":[r["id"]]});
                }
            }
            n["activeGeneration"] = r["generation"].clone();
            n["incarnation"] = who["incarnation"].clone();
            self.commit_phase(n, renewal)?;
            Ok::<_, RpcError>(Some(LaunchOutcome::Owned(r)))
        })?;
        match activation {
            Some(LaunchOutcome::Failed(e)) => {
                self.launch_failed(s, epoch, renewal, &RpcError::new(e.code, e.message))
            }
            Some(LaunchOutcome::Owned(r))
                if r["id"] == who["sessionId"] && r["generation"] == who["generation"] =>
            {
                if !renewal {
                    reg.observe(&self.read()?["activeBinding"], &r)?
                }
                Ok(Next::Again)
            }
            None => {
                if self.runtime.owns(text(&who["sessionId"])) {
                    reg.stop(who)?
                }
                Ok(Next::Idle)
            }
            _ => Ok(Next::Wait),
        }
    }
    fn launch_failed(&self, s: &Value, epoch: u64, renewal: bool, e: &RpcError) -> Step {
        let t = &s["transition"];
        let due = self.now() + DELAYS[num(&t["attempts"]).clamp(1, 3) as usize - 1];
        self.store.with_authority(|| {
            let mut n = self.read()?;
            if n["transition"]["id"] != t["id"] || n["transition"]["successor"] != t["successor"] || n["transition"]["phase"] != "launching" || renewal && (!self.permits(epoch) || n["desired"] != "enabled") {
                return Ok(Next::Idle);
            }
            let next = &mut n["transition"];
            remove(next, "successor");
            remove(next, "launchStartedAt");
            if !renewal {
                next["phase"] = "requested".into()
            }
            if renewal || !permanent(&e.code) {
                next["nextAttemptAt"] = iso(due).into()
            } else {
                remove(next, "nextAttemptAt")
            }
            remove(&mut n, "hold");
            if permanent(&e.code) {
                n["hold"] = if renewal {
                    json!({"code":"launch-configuration-failed","detail":format!("Error: {}",e.message),"sourceIds":[]})
                } else {
                    json!({"code":e.code,"detail":e.message,"sourceIds":[t["successor"]["sessionId"]]})
                };
            }
            self.commit_phase(n, renewal)?;
            Ok(if permanent(&e.code) { Next::Idle } else { Next::By(due) })
        })
    }
}
