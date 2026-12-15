use super::*;
use crate::store::InstructionStore;

pub(super) type Replays = HashMap<String, (Value, Option<String>)>;

pub(super) fn extend(out: &mut Value, source: &Value, keys: &[&str]) {
    for &key in keys {
        if let Some(value) = source.get(key) {
            out[key] = value.clone();
        }
    }
}

fn remote_control(provider: &str) -> String {
    match provider {
        "claude"=>"Launched with Claude Remote Control; it appears in the operator's phone session list once its first turn starts. The broker does not observe the link itself.".into(),
        "codex"=>"Launched with Codex remote control through its managed app-server; open it from the Codex app. The broker does not observe the link itself.".into(),
        _=>format!("{provider} orchestrators have no phone-reachable surface; open this peer from Fleet on the machine."),
    }
}

pub(super) fn created(
    binding: &Value,
    session: Option<&Value>,
    request: &Value,
    replayed: bool,
) -> Value {
    let mut result =
        json!({"outcome":"CREATED","sessionId":binding["sessionId"],"bindingKey":binding["key"]});
    if let Some(session) = session {
        extend(&mut result, session, &["name"]);
    }
    result["provider"] = binding["provider"].clone();
    result["model"] = binding.get("model").unwrap_or(&request["model"]).clone();
    extend(&mut result, binding, &["effort", "scope"]);
    if replayed {
        if let Some(session) = session {
            extend(&mut result, session, &["projectRoot"]);
        }
    } else {
        extend(&mut result, request, &["projectRoot"]);
    }
    result["createdBy"] = json!({});
    extend(
        &mut result["createdBy"],
        &binding["createdBy"],
        &["sessionId", "depth", "approval"],
    );
    result["grant"] = binding["grant"]["capabilities"].clone();
    result["brief"] = if replayed {
        json!({"delivery":"replayed","detail":"The original create has no durable first-instruction receipt; read the peer thread before sending anything again"})
    } else {
        json!({"delivery":"not-requested"})
    };
    result["remoteControl"] = remote_control(text(&binding["provider"])).into();
    result["warnings"] = json!([]);
    result
}

impl<R: Runtime> Orchestrators<R> {
    pub(super) fn replay(&self, p: &Value, cache: &mut Replays) -> Result<Option<Value>, RpcError> {
        let Some(mutation) = p["mutationId"].as_str() else {
            return Ok(None);
        };
        if !cache.contains_key(mutation) {
            let bindings = self.shared.bindings.lock().list().map_err(store_error)?;
            let Some(b) = bindings.iter().find(|b| {
                b["createdBy"]["sessionId"] == p["actorSessionId"]
                    && b["createdBy"]["mutationId"] == mutation
            }) else {
                return Ok(None);
            };
            let session = self.runtime.session(text(&b["sessionId"]));
            cache.insert(
                mutation.into(),
                (
                    created(b, session, p, true),
                    b["initialInstructionId"].as_str().map(str::to_owned),
                ),
            );
        }
        let (recorded, receipt) = cache.get(mutation).expect("recorded replay");
        let mut result = recorded.clone();
        if let Some(id) = receipt {
            result["brief"] = self.brief_state(text(&recorded["sessionId"]), id);
        }
        result["retrieval"] = "replay".into();
        Ok(Some(result))
    }

    pub(super) fn brief_state(&self, target: &str, id: &str) -> Value {
        let receipt = if let Some(queue) = self.runtime.instructions() {
            queue.receipt(target, id)
        } else {
            InstructionStore::new(&self.shared.ctx.state_dir)
                .list(Some(target))
                .map(|rows| rows.into_iter().find(|r| r["id"] == id))
                .map_err(store_error)
        };
        let row = match receipt {
            Ok(Some(row)) => row,
            Ok(None) => {
                return json!({"delivery":"failed","detail":format!("Initial instruction receipt {id} is missing; inspect the peer before retrying")});
            }
            Err(e) => {
                return json!({"delivery":"failed","detail":format!("{e}; inspect the peer and receipt {id} before retrying")});
            }
        };
        let status = text(&row["status"]);
        if matches!(status, "undelivered" | "cancelled") {
            return json!({"delivery":"failed","detail":format!("The brief was {status}: the peer reached a terminal state before consuming it")});
        }
        let mut brief =
            json!({"delivery":if status=="accepted" {"queued"} else {status},"instructionId":id});
        extend(&mut brief, &row, &["expectedTurn", "holdReason"]);
        brief
    }
}
