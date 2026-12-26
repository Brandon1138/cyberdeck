//! Writable RPCs over the broker's existing session assembly. No process, journal
//! or projection is reconstructed from a request.
#[path = "session_io_budget.rs"]
mod budget;
#[path = "session_io_detach.rs"]
mod detach;
#[path = "session_io_modal.rs"]
pub mod modal;
#[path = "session_io_params.rs"]
mod params;
#[path = "subscriptions.rs"]
mod subscriptions;
#[cfg(test)]
#[path = "session_io_tests.rs"]
pub(crate) mod tests;

use super::sessions::{Clients, Schema, core::SessionCore};
use crate::{
    jsjson,
    projection::sessions::Sessions,
    protocol::{ClientFrame, MethodResult, RpcError, ServerFrame},
    runtime::{AttachmentMode, RegistryError, SessionLifecyclePort, SessionLookupPort},
    server::{Connection, MethodRegistry, writers},
    store::{FleetDetachStore, StoreError},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use parking_lot::Mutex;
use serde_json::{Value, json, value::RawValue};
use std::sync::Arc;
use subscriptions::{Local, Peers};

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn rpc(e: RegistryError) -> RpcError {
    RpcError::new(e.code, e.message)
}
fn internal(e: impl ToString) -> RpcError {
    RpcError::new("INTERNAL_ERROR", e.to_string())
}
fn store_error(e: StoreError) -> RpcError {
    let code = match &e {
        StoreError::Io(err) => err
            .raw_os_error()
            .map(|n| format!("{:?}", nix::errno::Errno::from_raw(n)))
            .unwrap_or_else(|| "INTERNAL_ERROR".into()),
        StoreError::Record { .. } | StoreError::LockTimeout(_) | StoreError::Changed(_) => {
            "INTERNAL_ERROR".into()
        }
        StoreError::Sqlite(_) => "ERR_SQLITE_ERROR".into(),
        _ => e.code().into(),
    };
    RpcError::new(code, e.to_string())
}

// Buffer.from(s,"base64") accepts either alphabet, ignores noise and
// incomplete final sextets, and stops at the first '=' even mid-block.
fn decode(s: &str) -> Bytes {
    if let Ok(bytes) = STANDARD.decode(s) {
        return bytes.into();
    }
    let mut bytes = Vec::with_capacity(s.len() / 4 * 3);
    let mut bits = 0;
    let mut word = 0u16;
    for unit in jsjson::utf16_units(s) {
        let c = unit as u8;
        let digit = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        word = word << 6 | u16::from(digit);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((word >> bits) as u8)
        }
    }
    bytes.into()
}

type BudgetObserver = dyn Fn(&str, &Value) + Send + Sync;

pub struct SessionIo {
    core: Arc<SessionCore>,
    fleet: Clients,
    peers: Peers,
    detaches: Mutex<detach::History>,
    pub grants: Arc<modal::Grants>,
    local: Arc<Local>,
    adjusted: std::sync::OnceLock<Box<BudgetObserver>>,
}

impl SessionIo {
    // RT-SEAM(rt-agents): after non-local budget commits call budget_updated.
    // At startup use on_adjustment to enqueue enforcement, without reentering
    // the journal. Pass grants.evaluate the executor's resolved source cwd.
    /// Called by the coordination observer after another owner commits
    /// a budget observation, declaration or enforcement transition.
    pub fn budget_updated(&self) {
        self.local.publish();
    }

    /// Scheduling hook for the broker's worker budget enforcer. Called
    /// after a new revision commits, never for a replay or a refusal.
    pub fn on_adjustment(&self, notify: impl Fn(&str, &Value) + Send + Sync + 'static) -> bool {
        self.adjusted.set(Box::new(notify)).is_ok()
    }

    async fn request(
        self: Arc<Self>,
        connection: Connection,
        method: &'static str,
        params: Box<RawValue>,
    ) -> MethodResult {
        let (peer, turn) = self.peers.enter(&connection, &self.core);
        // Keep ownership through the durable event even on a broken pipe.
        tokio::spawn(async move {
            let _order = turn.wait().await;
            let (params, bytes) = if params.get().len() > 4096 {
                writers::spawn(move || parse_input(method, &params))
                    .await
                    .map_err(internal)??
            } else {
                parse_input(method, &params)?
            };
            self.operate(&peer, method, &params, bytes).await
        })
        .await
        .map_err(internal)?
    }

    async fn operate(
        self: Arc<Self>,
        peer: &Arc<subscriptions::Peer>,
        method: &str,
        params: &Value,
        bytes: Bytes,
    ) -> MethodResult {
        let id = text(&params["sessionId"]);
        if method != "session.detach" && self.core.maintenance.lock().as_deref() == Some(id) {
            return Err(RpcError::new(
                "STRIGOI_FROZEN",
                "Resident transport is detached",
            ));
        }
        let registry = self.core.registry();
        let client = peer.id();
        match method {
            "session.attach" | "session.watch" => {
                let mode = if method == "session.watch" {
                    AttachmentMode::Watch
                } else {
                    AttachmentMode::Control
                };
                let identity = params["detachIdentity"]
                    .as_str()
                    .filter(|_| mode == AttachmentMode::Control)
                    .map(str::to_owned);
                let sink = peer.attach(id, mode, identity);
                let replay = registry
                    .attach(id, client, mode, sink)
                    .await
                    .inspect_err(|_| {
                        peer.remove(id);
                    })
                    .map_err(rpc)?;
                let record = registry.get(id).map_err(rpc)?;
                let data = if replay.len() > 64 * 1024 {
                    tokio::task::spawn_blocking(move || STANDARD.encode(replay))
                        .await
                        .map_err(internal)?
                } else {
                    STANDARD.encode(replay)
                };
                Ok(json!({"session":record,"data":data}))
            }
            "session.detach" => {
                let identity = peer.identity(id);
                registry.detach(id, client).await.map_err(rpc)?;
                peer.remove(id);
                if let Some(identity) = identity {
                    let id = id.to_owned();
                    writers::spawn(move || self.detaches.lock().record(&identity, &id))
                        .await
                        .map_err(internal)??;
                }
                Ok(json!({"detached":true}))
            }
            _ => {
                let owner = match peer.mode(id) {
                    Some(AttachmentMode::Watch) => {
                        return Err(RpcError::new(
                            "NOT_SESSION_CONTROLLER",
                            "Watch clients are read-only",
                        ));
                    }
                    Some(AttachmentMode::Control) => Some(client),
                    None => None,
                };
                if method == "session.send" {
                    registry.write(id, owner, bytes).await.map_err(rpc)?;
                    Ok(json!({"sent":true}))
                } else {
                    if let Some(generation) = params["expectedGeneration"].as_f64() {
                        registry
                            .submit_guarded(
                                id,
                                owner,
                                text(&params["readyMessage"]),
                                generation as u64,
                            )
                            .await
                            .map_err(rpc)?;
                    } else {
                        registry
                            .submit(id, owner, text(&params["message"]))
                            .await
                            .map_err(rpc)?;
                    }
                    self.fleet.invalidate();
                    Ok(json!({"submitted":true}))
                }
            }
        }
    }

    /// The non-RPC protocol has no acknowledgement on success. A bare
    /// detach, unlike session.detach, never changes explicit Fleet history.
    pub async fn control_frame(
        &self,
        connection: &Connection,
        frame: ClientFrame,
    ) -> Option<ServerFrame> {
        let (peer, turn) = self.peers.enter(connection, &self.core);
        let core = self.core.clone();
        let client = connection.id.to_string();
        let result = tokio::spawn(async move {
            let _order = turn.wait().await;
            let registry = core.registry();
            match frame {
                ClientFrame::Detach { session_id } => {
                    registry.detach(&session_id, &client).await.map_err(rpc)?;
                    peer.remove(&session_id);
                    Ok(())
                }
                ClientFrame::Input { session_id, data }
                    if peer.mode(&session_id) == Some(AttachmentMode::Control) =>
                {
                    let data = writers::spawn(move || decode(&data))
                        .await
                        .map_err(internal)?;
                    registry
                        .write(&session_id, Some(&client), data)
                        .await
                        .map_err(rpc)
                }
                ClientFrame::Resize {
                    session_id,
                    cols,
                    rows,
                } if peer.mode(&session_id) == Some(AttachmentMode::Control) => registry
                    .resize(&session_id, Some(&client), cols as u16, rows as u16)
                    .map_err(rpc),
                _ => Err(RpcError::invalid_frame("Watch clients are read-only")),
            }
        })
        .await
        .unwrap_or_else(|e| Err(internal(e)));
        result.err().map(ServerFrame::ProtocolError)
    }
}

fn parse_input(method: &str, params: &RawValue) -> Result<(Value, Bytes), RpcError> {
    let p = params::parse(method, params)?;
    let data = decode(text(&p["data"]));
    Ok((p, data))
}

async fn command(io: Arc<SessionIo>, params: Box<RawValue>) -> MethodResult {
    let core = &io.core;
    let cmd = writers::spawn(move || params::parse("local.worker.v1.command", &params))
        .await
        .map_err(internal)??;
    let id = text(&cmd["workerId"]);
    let session = core
        .registry()
        .session(id)
        .map_err(|_| RpcError::new("WORKER_NOT_FOUND", format!("Worker {id} is unknown")))?;
    if session.lock().record["kind"] == "orchestrator" {
        return Err(RpcError::new(
            "NOT_A_WORKER",
            format!("Session {id} is an orchestrator"),
        ));
    }
    let terminal = core.worker_truth(id).map_err(rpc)?["terminal"] == true;
    let mut result = json!({"schemaVersion":1,"action":cmd["action"],"workerId":id,"mutationId":cmd["mutationId"],
        "status":"accepted","revision":null});
    if cmd["action"] == "stop" {
        if terminal {
            result["status"] = "already-terminal".into();
            return Ok(result);
        }
        core.stop(id, false).await.map_err(rpc)?;
    } else {
        if terminal && cmd["action"] == "reduce-budget" {
            return Err(RpcError::new(
                "WORKER_TERMINAL",
                format!("Worker {id} is terminal; its budget cannot be reduced"),
            ));
        }
        let updates = io.clone();
        let mutation = writers::spawn(move || budget::adjust(&updates, &cmd))
            .await
            .map_err(internal)??;
        if mutation["subjectId"] != result["workerId"]
            || mutation["mutationId"] != result["mutationId"]
        {
            return Err(RpcError::new(
                "BUDGET_RESULT_MISMATCH",
                "Budget coordinator returned a result for a different worker or mutation",
            ));
        }
        result["status"] = if mutation["idempotentReplay"] == true {
            "idempotent"
        } else {
            "updated"
        }
        .into();
        result["revision"] = mutation["revision"].clone();
    }
    io.local.publish();
    Ok(result)
}

pub(crate) fn register(registry: &mut MethodRegistry, sessions: Arc<Sessions>) -> Arc<SessionIo> {
    let core = registry.sessions().expect("writable session assembly");
    let local = Local::install(registry, sessions.clone());
    let root = &sessions.shared.ctx.state_dir;
    let io = Arc::new(SessionIo {
        core,
        fleet: registry.fleet_clients.clone(),
        peers: Peers::default(),
        detaches: Mutex::new(detach::History::new(root)),
        grants: Arc::new(modal::Grants::new(root)),
        local,
        adjusted: Default::default(),
    });
    let grants = io.grants.clone();
    registry.register("modal.answers", move |_, params: Box<RawValue>| {
        let grants = grants.clone();
        async move {
            writers::spawn(move || grants.request(&params::parse("modal.answers", &params)?))
                .await
                .map_err(internal)?
        }
    });
    // Keep conditional clears on the same write tail as explicit detaches.
    let target = io.clone();
    registry.wrap_read("fleet.reattach", move |_| {
        Box::new(move |_, params: Box<RawValue>| {
            let io = target.clone();
            async move {
                writers::spawn(move || {
                    let params = params::parse("fleet.reattach", &params)?;
                    let key = text(&params["detachIdentity"]);
                    io.detaches.lock().resolve(&io.core, key)
                })
                .await
                .map_err(internal)?
            }
        })
    });
    for name in [
        "session.attach",
        "session.watch",
        "session.detach",
        "session.send",
        "session.submit",
    ] {
        let service = io.clone();
        registry.register(name, move |connection, params: Box<RawValue>| {
            let service = service.clone();
            async move { service.request(connection, name, params).await }
        });
    }
    let service = io.clone();
    registry.register(
        "local.worker.v1.command",
        move |_, params: Box<RawValue>| {
            let task = tokio::spawn(command(service.clone(), params));
            async move { task.await.map_err(internal)? }
        },
    );
    io
}
