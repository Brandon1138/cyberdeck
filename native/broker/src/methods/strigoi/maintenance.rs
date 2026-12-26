//! Explicit operator handoff. No tool/agent route, no credentials on the
//! public wire. All successful responses require a live supervisor challenge.
use super::*;
use crate::{
    methods::sessions::core::SessionCore,
    runtime::process::resident::{self, Action, Manifest, Phase},
    server::{Connection, writers},
};
use serde::Deserialize;
use uuid::Uuid;

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Operation {
    Prepare,
    Status,
    Abort,
    Adopt,
    #[serde(skip)]
    Shutdown,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    kind: String,
    quote: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    action: Operation,
    request_id: String,
    approval: Option<Approval>,
    /// The operator accepts that every other session ends with this broker.
    #[serde(default)]
    stop_other_sessions: bool,
}
impl Request {
    fn parse(raw: &RawValue) -> Result<(Self, Uuid)> {
        let invalid = || code("INVALID_REQUEST");
        let req: Self = serde_json::from_str(raw.get()).map_err(|_| invalid())?;
        let id = Uuid::parse_str(&req.request_id).map_err(|_| invalid())?;
        if id.is_nil()
            || id.to_string() != req.request_id
            || (req.stop_other_sessions && req.action != Operation::Prepare)
            || req.approval.as_ref().is_some_and(|a| {
                req.action != Operation::Prepare
                    || a.kind != "operator-request"
                    || blank(&a.quote)
                    || a.quote.len() > 8192
            })
        {
            return Err(invalid());
        }
        Ok((req, id))
    }
}
fn operator(root: &Path, peer: Option<u32>, id: Uuid) -> Result<()> {
    let denied = || code("STRIGOI_OPERATOR_REQUIRED");
    let pid = peer.ok_or_else(denied)?;
    let path = root.join(format!("maintenance-{id}.operator"));
    let owner = resident::private_file(&path, 32).map_err(|_| denied())?;
    if pid <= 1 || owner != pid.to_string().as_bytes() {
        return Err(denied());
    }
    Ok(())
}

pub(super) fn register(
    registry: &mut MethodRegistry,
    control: Arc<Control>,
    core: Arc<SessionCore>,
) {
    let guard = control.clone();
    let owner = core.clone();
    registry.wrap_read("broker.shutdown", move |normal| {
        Box::new(move |conn: Connection, raw: Box<RawValue>| {
            let guard = guard.clone();
            let owner = owner.clone();
            let normal = normal.clone();
            async move {
                if owner.maintenance.lock().is_some() {
                    let peer = conn.operator_peer;
                    writers::spawn(move || {
                        let pending = pending(&owner)
                            .map_err(|_| code("STRIGOI_HANDOFF_UNVERIFIED"))?
                            .ok_or_else(|| code("STRIGOI_HANDOFF_UNVERIFIED"))?;
                        operator(owner.resident_root(), peer, pending.request)?;
                        let proof =
                            guard.maintain(&owner, Operation::Shutdown, pending.request, false)?;
                        if proof["phase"] != "detached" || proof["ready"] != true {
                            return Err(code("STRIGOI_HANDOFF_UNVERIFIED"));
                        }
                        Ok(())
                    })
                    .await
                    .map_err(internal)??;
                }
                normal.call(conn, raw).await
            }
        })
    });
    registry.register(
        "strigoi.maintenance",
        move |conn: Connection, raw: Box<RawValue>| {
            let control = control.clone();
            let core = core.clone();
            async move {
                writers::spawn(move || {
                    let (req, id) = Request::parse(&raw)?;
                    operator(core.resident_root(), conn.operator_peer, id)?;
                    control.maintain(&core, req.action, id, req.stop_other_sessions)
                })
                .await
                .map_err(internal)?
            }
        },
    );
}

// Fail closed even if the supervisor unexpectedly exits between the
// operator's detached proof and replacement startup. This file only inhibits
// automatic recovery. It can never create a runtime, or suffice for adoption.
#[derive(serde::Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Pending {
    request: Uuid,
    identity: resident::Identity,
    provider: u32,
    supervisor: u32,
    /// Bound at prepare. Shutdown rereads it rather than trusting a later caller.
    /// Omitted when false, so a rollback build can still read an ordinary handoff.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    stop_other_sessions: bool,
}
fn pending(core: &SessionCore) -> std::result::Result<Option<Pending>, &'static str> {
    match resident::private_file(&core.handoff_path(), 4096) {
        Ok(data) => serde_json::from_slice(&data).map(Some).map_err(|_| UNKNOWN),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(UNKNOWN),
    }
}
type Proof = std::result::Result<Phase, &'static str>;
const UNKNOWN: &str = "supervisor-unverified";
const STALE: &str = "identity-mismatch";
const BUSY: &str = "resident-busy";
const OTHER: &str = "other-live-sessions";

impl Control {
    pub(in crate::methods) fn maintenance_held(&self) -> bool {
        self.runtime.maintenance_held()
    }
    fn maintain(
        self: &Arc<Self>,
        core: &SessionCore,
        action: Operation,
        request: Uuid,
        stop_other_sessions: bool,
    ) -> MethodResult {
        let mut out = json!({"phase":"held","requestId":request,"ready":false,
            "sessionId":null,"incarnation":null,"generation":null,
            "supervisorPid":null,"brokerPid":std::process::id()});
        let result = (|| -> Proof {
            let _guard = core
                .maintenance_guard()
                .map_err(|_| "session-operation-in-progress")?;
            self.store.with_authority(|| {
                let s = self.read().map_err(|_| "resident-state-unavailable")?;
                let who = identity(&s);
                for key in ["sessionId", "incarnation", "generation"] {
                    out[key] = who[key].clone();
                }
                let id = who["sessionId"].as_str().ok_or("no-resident")?;
                if s["desired"] != "enabled" {
                    return Err("resident-suspended");
                }
                if !terminal(&s["transition"]) || s.get("hold").is_some() {
                    return Err("resident-held");
                }
                let session = core.registry().session(id).map_err(|_| STALE)?;
                let record = session.lock().record.clone();
                if record["generation"] != who["generation"]
                    || record["kind"] != "orchestrator"
                    || record["provider"] != "codex"
                    || record["executionState"] != "active"
                    || !record["exitCode"].is_null()
                    || record["executor"] == "orbstack-container"
                {
                    return Err("unsupported-runtime");
                }
                if !Manifest::path(core.resident_root())
                    .try_exists()
                    .map_err(|_| UNKNOWN)?
                {
                    return Err("unsupported-broker-local-resident");
                }
                let manifest = Manifest::load(core.resident_root(), &core.resident_socket)
                    .map_err(|_| UNKNOWN)?;
                if manifest.identity.session.to_string() != id
                    || manifest.identity.incarnation != num(&who["incarnation"])
                    || manifest.identity.generation != num(&who["generation"])
                    || record["pid"] != manifest.provider
                {
                    return Err(STALE);
                }
                let prior = pending(core)?;
                // Only a prepare can choose the scope. Every later step inherits
                // what was recorded, and a replayed prepare must repeat it.
                let stop_other_sessions = match &prior {
                    Some(p) if action != Operation::Prepare => p.stop_other_sessions,
                    _ => stop_other_sessions,
                };
                let intent = Pending {
                    request,
                    identity: manifest.identity.clone(),
                    provider: manifest.provider,
                    supervisor: manifest.supervisor,
                    stop_other_sessions,
                };
                if prior.as_ref().is_some_and(|p| p != &intent) {
                    return Err(STALE);
                }
                // Detaching and stopping are the steps that can cost another
                // session its broker. Reattaching or reading status cannot, and
                // must still work after an abort leaves those sessions running.
                if matches!(action, Operation::Prepare | Operation::Shutdown)
                    && !stop_other_sessions
                    && !core.safe_blast_radius(id)
                {
                    return Err(OTHER);
                }
                let pending = core.maintenance.lock().clone();
                if pending.as_deref().is_some_and(|other| other != id) {
                    return Err(STALE);
                }
                let phase =
                    self.handoff(core, &manifest, &who, action, request, pending.is_some())?;
                if phase == Phase::Detached && prior.is_none() {
                    crate::store::files::write_atomic_private_file(
                        &core.handoff_path(),
                        serde_json::to_vec(&intent).map_err(|_| UNKNOWN)?,
                    )
                    .map_err(|_| UNKNOWN)?;
                    if manifest
                        .probe(Action::Status, Some(request))
                        .map_err(|_| UNKNOWN)?
                        != Phase::Detached
                    {
                        return Err(UNKNOWN);
                    }
                }
                if action == Operation::Shutdown && phase == Phase::Detached {
                    core.seal_shutdown();
                }
                out["supervisorPid"] = manifest.supervisor.into();
                Ok(phase)
            })
        })();
        match result {
            Ok(phase) => {
                out["phase"] = match phase {
                    Phase::Detached => "detached",
                    Phase::Attached => "attached",
                    Phase::Aborted => "aborted",
                    Phase::Stopping => "held",
                }
                .into();
                out["ready"] = (phase != Phase::Stopping).into();
                if matches!(phase, Phase::Attached | Phase::Aborted) {
                    self.wake();
                }
            }
            Err(reason) => out["reason"] = reason.into(),
        }
        Ok(out)
    }

    fn handoff(
        &self,
        core: &SessionCore,
        manifest: &Manifest,
        who: &Value,
        action: Operation,
        request: Uuid,
        pending: bool,
    ) -> Proof {
        let id = text(&who["sessionId"]);
        let registry = core.registry();
        let session = registry.session(id).map_err(|_| STALE)?;
        let check = |op| manifest.probe(op, Some(request)).map_err(|_| UNKNOWN);
        let local = || {
            let r = session.lock();
            r.active()
                && !r.stop_requested
                && r.handle.as_ref().is_some_and(|h| {
                    h.resident_supervisor() == Some(manifest.supervisor)
                        && h.pid() == manifest.provider
                        && h.connected()
                })
        };
        let attached = |phase| {
            if !matches!(phase, Phase::Attached | Phase::Aborted) || !local() {
                return Err(UNKNOWN);
            }
            if self
                .registry()
                .map_err(|_| UNKNOWN)?
                .modal_open(who)
                .map_err(|_| UNKNOWN)?
            {
                return Err("provider-permission-modal");
            }
            Ok(phase)
        };
        let detached = || {
            let fenced = core.maintenance.lock().as_deref() == Some(id);
            if !fenced
                || session.lock().handle.is_some()
                || check(Action::Status)? != Phase::Detached
            {
                return Err(UNKNOWN);
            }
            Ok(Phase::Detached)
        };
        if !pending {
            // Replaying a completed operation must never detach it again.
            if let Ok(phase) = check(Action::Status) {
                return attached(phase);
            }
            if action != Operation::Prepare || !local() {
                return Err(UNKNOWN);
            }
            check(Action::Check)?;
            if self
                .registry()
                .map_err(|_| UNKNOWN)?
                .modal_open(who)
                .map_err(|_| UNKNOWN)?
            {
                return Err("provider-permission-modal");
            }
            if !self.admission.try_freeze(who) {
                return Err(BUSY);
            }
            let handle = match registry.withdraw_resident(id, manifest.supervisor) {
                Ok(handle) => handle,
                Err(_) => {
                    self.admission.reopen(who);
                    return Err(BUSY);
                }
            };
            *core.maintenance.lock() = Some(id.into());
            self.lifecycle.fence();
            // The release frame is queued after all previously admitted
            // writes. A lost acknowledgement leaves admission closed.
            handle.release_resident(request).map_err(|_| UNKNOWN)?;
            return detached();
        }

        match action {
            Operation::Status | Operation::Shutdown => detached(),
            Operation::Prepare => {
                if check(Action::Prepare)? != Phase::Detached {
                    return Err(UNKNOWN);
                }
                detached()
            }
            Operation::Abort | Operation::Adopt => {
                let op = if action == Operation::Abort {
                    Action::Abort
                } else {
                    Action::Adopt
                };
                if !local() {
                    detached()?;
                    let limit = registry.replay_bytes_for(&session.lock().record);
                    let handle = manifest
                        .attach(op, Some(request), limit)
                        .map_err(|_| UNKNOWN)?;
                    core.reconnect(id, handle).map_err(|_| UNKNOWN)?;
                }
                // Retry the final proof on a lost response. Never install a
                // second subscription or silently launch a new conversation.
                let confirmed = check(Action::Status).and_then(attached).and_then(|phase| {
                    core.clear_handoff().map_err(|_| UNKNOWN)?;
                    Ok(phase)
                });
                let phase = match confirmed {
                    Ok(phase) => phase,
                    Err(reason) => {
                        // A failed final proof must leave neither a writable
                        // handle nor an owner that will be killed at shutdown.
                        drop(registry.withdraw_resident(id, manifest.supervisor));
                        return Err(reason);
                    }
                };
                *core.maintenance.lock() = None;
                self.admission.reopen(who);
                Ok(phase)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };
    #[test]
    fn operator_requires_exact_private_scope_and_peer() {
        let root = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let path = root.path().join(format!("maintenance-{id}.operator"));
        let original = root.path().join("original");
        crate::store::files::write_atomic_private_file(&original, b"345").unwrap();
        symlink(&original, &path).unwrap();
        assert!(operator(root.path(), Some(345), id).is_err());
        fs::remove_file(&path).unwrap();
        fs::hard_link(&original, &path).unwrap();
        assert!(operator(root.path(), Some(345), id).is_err());
        fs::remove_file(&original).unwrap();
        assert!(operator(root.path(), None, id).is_err());
        assert!(operator(root.path(), Some(344), id).is_err());
        assert!(operator(root.path(), Some(345), Uuid::new_v4()).is_err());
        operator(root.path(), Some(345), id).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(operator(root.path(), Some(345), id).is_err());
    }
    #[test]
    fn caller_cannot_supply_identity_authority_or_shutdown() {
        let parse = |value: Value| {
            Request::parse(&RawValue::from_string(value.to_string()).unwrap()).is_ok()
        };
        let id = Uuid::new_v4();
        for action in ["prepare", "status", "abort", "adopt"] {
            assert!(parse(json!({"action":action,"requestId":id})));
        }
        let approval = json!({"kind":"operator-request","quote":"upgrade"});
        assert!(parse(
            json!({"action":"prepare","requestId":id,"approval":approval})
        ));
        for value in [
            json!({"action":"adopt","requestId":id,"approval":approval}),
            json!({"action":"prepare","requestId":id,"approval":{"kind":"operator-request","quote":" "}}),
            json!({"action":"shutdown","requestId":id}),
            json!({"action":"prepare","requestId":"../outside"}),
            json!({"action":"prepare","requestId":id,"actorSessionId":"agent"}),
            json!({"action":"prepare","requestId":id,"operator":true}),
            json!({"action":"adopt","requestId":id,"supervisorPid":1}),
        ] {
            assert!(!parse(value));
        }
    }
}
