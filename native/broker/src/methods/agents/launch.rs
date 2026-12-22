use super::{catalog::CONTRACT, live::*, policy};
use std::sync::mpsc;

pub(crate) type Activation = dyn Fn(&Value) -> Result<(), RpcError> + Send + Sync;

/// The blocking admission owner keeps the resident permit through the executor's
/// spawn. No registry lock, store guard or credential crosses a task boundary.
pub(crate) struct Hook {
    actor: String,
    feed: Arc<Feed>,
    activate: Arc<Activation>,
    release: Mutex<Option<mpsc::Receiver<()>>>,
    pub(crate) failure: Arc<Mutex<Option<RpcError>>>,
}
impl Hook {
    pub(crate) fn new(
        live: &Live,
        actor: &str,
        activate: impl Fn(&Value) -> Result<(), RpcError> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            actor: actor.into(),
            feed: live.feed.clone(),
            activate: Arc::new(activate),
            release: Default::default(),
            failure: Default::default(),
        })
    }
}
impl LaunchHooks for Hook {
    fn acquire(&self) -> Task<'_, Box<dyn Send>> {
        let (sender, receiver) = mpsc::sync_channel::<()>(0);
        *self.release.lock() = Some(receiver);
        Box::pin(async move { Ok(Box::new(sender) as Box<dyn Send>) })
    }
    fn before_spawn<'a>(&'a self, record: &'a Value) -> Task<'a> {
        let closed = self
            .release
            .lock()
            .take()
            .expect("acquired before activation");
        let (ready, rx) = tokio::sync::oneshot::channel();
        let feed = self.feed.clone();
        let actor = self.actor.clone();
        let activate = self.activate.clone();
        let record = record.clone();
        let error = self.failure.clone();
        writers::spawn(move || {
            let run = || {
                let _permit = if actor.is_empty() {
                    None
                } else {
                    feed.mutation_permit(&actor)?
                };
                activate(&record)?;
                Ok::<_, RpcError>(_permit)
            };
            match run() {
                Ok(_permit) => {
                    let _ = ready.send(Ok(()));
                    let _ = closed.recv();
                }
                Err(e) => {
                    let msg = e.message.clone();
                    *error.lock() = Some(e);
                    let _ = ready.send(Err(RegistryError::new("LAUNCH_FAILED", msg)));
                }
            }
        });
        Box::pin(async move {
            rx.await
                .map_err(|e| RegistryError::new("INTERNAL_ERROR", e.to_string()))?
        })
    }
}

type Started = Result<Value, (RpcError, Option<String>)>;
fn name(p: &Value) -> String {
    let prompt = if p["profile"] == "scout" {
        &p["brief"]["objective"]
    } else {
        &p["prompt"]
    };
    p["name"].as_str().map(str::to_owned).unwrap_or_else(|| {
        text(prompt)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(72)
            .collect()
    })
}
fn scout_prompt(b: &Value) -> String {
    let mut lines = vec![
        "CYBERDECK SCOUT PROFILE — TIER 1".into(),
        String::new(),
        format!("Objective: {}", text(&b["objective"])),
    ];
    if let Some(h) = b["hypothesisId"].as_str() {
        lines.push(format!("Hypothesis ID: {h}"))
    }
    lines.push(format!(
        "Scope allowlist: {}",
        array(&b["scope"])
            .iter()
            .map(text)
            .collect::<Vec<_>>()
            .join(", ")
    ));
    lines.push("Questions:".into());
    lines.extend(
        array(&b["questions"])
            .iter()
            .map(|q| format!("- {}", text(q))),
    );
    lines.push(format!("Stop condition: {}", text(&b["stopCondition"])));
    lines.push(format!(
        "Budget: wall-clock cap {}ms",
        b["budget"]["maxWallClockMs"]
    ));
    lines.push(text(&CONTRACT["scout"]).into());
    lines.join("\n")
}
impl Live {
    pub(super) fn start_many(self: &Arc<Self>, p: Value) -> MethodResult {
        let tasks=array(&p["workers"]).iter().cloned().map(|mut w|{
            let live=self.clone();
            w["actorSessionId"]=p["actorSessionId"].clone();
            writers::spawn(move||{
                let mut out=json!({"ok":true});
                match live.start_worker(w.clone()){
                    Ok(row)=>merge(&mut out,row),
                    Err((e,id))=>{
                        let scout=w["profile"]=="scout";
                        out=json!({"ok":false,"name":name(&w),"provider":if scout{"cursor"}else{text(&w["provider"])}});
                        if scout{out["model"]="composer".into();out["profile"]="scout".into();}
                        else{copy(&mut out,&w,&["model"]);}
                        out["error"]=json!({"code":e.code,"message":e.message});
                        if let Some(id)=id{out["error"]["sessionId"]=id.into()}
                    }
                }
                out
            })
        }).collect::<Vec<_>>();
        let results = block(futures::future::join_all(tasks));
        results
            .into_iter()
            .map(|r| r.map_err(internal))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array)
    }

    fn authorize_start(&self, p: &Value, initial: bool) -> MethodResult {
        let b = self.require(text(&p["actorSessionId"]), false)?;
        if !allows(&b, "worker.start", &p["cwd"]) {
            return Err(RpcError::new(
                "CAPABILITY_DENIED",
                "worker.start is outside this orchestrator's grant",
            ));
        }
        if text(&p["model"])
            .split(['-', '_', '.', ':'])
            .any(|piece| piece.eq_ignore_ascii_case("fable"))
            && !allows(&b, "worker.start.fable", &p["cwd"])
        {
            return Err(RpcError::new(
                "CAPABILITY_DENIED",
                if initial {
                    "Fable workers are disabled for this orchestrator; the operator can run /fable-workers on"
                } else {
                    "worker.start.fable is outside this orchestrator's grant"
                },
            ));
        }
        Ok(b)
    }
    fn scout_grant(&self, p: &Value) -> Result<(), RpcError> {
        let cwd = text(&p["cwd"]);
        for entry in array(&p["brief"]["scope"]).iter().map(text) {
            if entry.starts_with(['/', '!']) {
                return Err(RpcError::new(
                    "CAPABILITY_DENIED",
                    format!("Scout scope must be a relative path/glob allowlist entry: {entry}"),
                ));
            }
            let mut depth = 0_i64;
            for step in entry.split('/') {
                match step {
                    "" | "." => (),
                    ".." => depth -= 1,
                    _ => depth += 1,
                }
                if depth < 0 {
                    return Err(RpcError::new(
                        "CAPABILITY_DENIED",
                        format!("Scout scope escapes worker cwd: {entry}"),
                    ));
                }
            }
        }
        let status = self.egress(&json!({"root":cwd}));
        if status.as_ref().is_ok_and(|v| v["enabled"] == true) {
            return Ok(());
        }
        let detail = status
            .err()
            .map(|e| format!("Grant check: {}. ", e.message))
            .unwrap_or_default();
        let quoted = cwd.replace('\'', "'\\''");
        Err(RpcError::new(
            "SCOUT_EGRESS_NOT_GRANTED",
            format!(
                "Cursor Composer Scout source egress is not operator-granted for exact repository root {cwd}. {detail}Operator remedy: cyberdeck scout-egress on --root '{quoted}'"
            ),
        ))
    }

    fn plan(&self, p: &Value) -> Result<(Value, String, Vec<&'static str>), RpcError> {
        let actor = text(&p["actorSessionId"]);
        self.authorize_start(p, true)?;
        let mut req = json!({"cwd":p["cwd"],"detached":true,"parentSessionId":actor,"kind":"worker","role":"worker","name":name(p)});
        if p["profile"] == "scout" {
            self.scout_grant(p)?;
            merge(
                &mut req,
                json!({"provider":"cursor","model":"composer","approvalMode":"auto","sandbox":"read-only","workerMode":"normal","profile":"scout","brief":p["brief"],"leasePolicy":p["leasePolicy"].as_str().unwrap_or("expire-and-discard")}),
            );
            return Ok((req, scout_prompt(&p["brief"]), vec![]));
        }
        copy(
            &mut req,
            p,
            &[
                "provider",
                "model",
                "effort",
                "approvalMode",
                "executor",
                "executionProfile",
                "workspace",
                "workerMode",
            ],
        );
        let cursor = p["provider"] == "cursor";
        req["sandbox"] = p["sandbox"]
            .as_str()
            .unwrap_or(if cursor || p["provider"] == "claude" {
                "workspace-write"
            } else {
                "read-only"
            })
            .into();
        if cursor {
            if req["sandbox"] == "read-only" || req["approvalMode"] == "prompt" {
                return Err(RpcError::new(
                    "PROVIDER_APPROVAL_MODE_UNSUPPORTED",
                    "Managed Cursor workers require workspace-write and Run Everything. Use the Scout profile for read-only inspection.",
                ));
            }
            req["approvalMode"] = "auto".into();
        } else {
            self.approval(&mut req)?;
        }
        self.worker.validate_worker(&req)?;
        if req.get("workspace").is_some() {
            super::workspace::validate(&mut req)?;
        }
        if matches!(text(&req["provider"]), "antigravity" | "grok")
            && req["sandbox"] == "workspace-write"
            && (req["approvalMode"] == "auto"
                || req["writableRoots"]
                    .as_array()
                    .is_some_and(|roots| !roots.is_empty())
                || req["workspace"]["writableRoots"]
                    .as_array()
                    .is_some_and(|roots| !roots.is_empty()))
        {
            return Err(RpcError::new(
                "PROVIDER_SANDBOX_UNSUPPORTED",
                if req["provider"] == "grok" {
                    "Grok Build workspace-write requires interactive approval and a single workspace."
                } else {
                    "Antigravity workspace-write requires interactive approval and a single workspace."
                },
            ));
        }
        if req.get("workerMode").is_none() {
            req["workerMode"] = self.mode()?.into()
        }
        let warnings = policy::warnings(&req, false);
        Ok((req, text(&p["prompt"]).to_owned(), warnings))
    }

    pub(super) fn start_worker(self: &Arc<Self>, p: Value) -> Started {
        let actor = text(&p["actorSessionId"]).to_owned();
        let err = |e| (e, None);
        self.feed
            .dispatch_preflight(&actor, "worker.start")
            .map_err(err)?;
        let (req, prompt, warnings) = self.plan(&p).map_err(err)?;
        self.feed
            .admitted(&actor, || self.authorize_start(&p, false))
            .map_err(err)?;
        let live = self.clone();
        let registered = Arc::new(Mutex::new(None));
        let activated = registered.clone();
        let hook = Hook::new(self, &actor, move |record| {
            OrchestratorStore::with_binding_authority(&live.shared.ctx.state_dir, || {
                let binding = live.authorize_start(&p, false)?;
                workers::launch(live.shared.clone(), record, &binding, p.get("budget"))?;
                *activated.lock() = Some(text(&record["id"]).to_owned());
                Ok(())
            })
            .map_err(internal)?
        });
        let result = block(
            self.core
                .start(req, Some(prompt), None, None, Some(hook.clone())),
        );
        let worker = match result {
            Ok(w) => w,
            Err(e) => {
                if let Some(id) = registered.lock().take() {
                    workers::failed(self.shared.clone(), &id, &e.message).map_err(err)?;
                }
                let id = e.session_id.clone();
                return Err((hook.failure.lock().take().unwrap_or_else(|| rpc(e)), id));
            }
        };
        let id = text(&worker["id"]);
        let mut out = json!({"sessionId":id,"name":worker["name"],"provider":worker["provider"]});
        copy(&mut out, &worker, &["model", "effort", "profile"]);
        if !warnings.is_empty() {
            out["warnings"] = json!(warnings)
        }
        out["completionTarget"] = 1.into();
        if worker["profile"] == "scout" {
            copy(&mut out, &worker, &["effectiveState"]);
            copy(&mut out, &worker["scout"], &["reportPath"]);
            out["artifacts"] = json!({"sessionId":id,"card":format!("scout://{id}/card"),"evidence":format!("scout://{id}/evidence"),"trace":format!("scout://{id}/trace")});
        }
        Ok(out)
    }
}
