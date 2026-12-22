use super::*;
use crate::store::InstructionStore;

use rusqlite::{Connection, OptionalExtension, params};

/// One private temporary database for all creators. Empty filename means
/// SQLite can spill pages to an automatically deleted file. No durable state,
/// no per-creator connection, no eviction that could resurrect an old launch.
#[derive(Default)]
pub(super) struct Replays {
    db: Option<Connection>,
    failed: bool,
}

impl Replays {
    fn connection(&mut self) -> Result<&Connection, RpcError> {
        if self.failed {
            return Err(internal("Peer replay storage unavailable"));
        }
        if self.db.is_none() {
            let db = Connection::open("").map_err(internal)?;
            db.execute_batch(
                "PRAGMA cache_size=-512; PRAGMA synchronous=OFF;
                 CREATE TABLE replay(actor TEXT, mutation TEXT, result TEXT NOT NULL, receipt TEXT,
                   PRIMARY KEY(actor,mutation)) WITHOUT ROWID;",
            )
            .map_err(internal)?;
            self.db = Some(db);
        }
        Ok(self.db.as_ref().expect("initialized above"))
    }

    fn get(
        &mut self,
        actor: &str,
        mutation: &str,
    ) -> Result<Option<(Value, Option<String>)>, RpcError> {
        let row: Option<(String, Option<String>)> = self
            .connection()?
            .query_row(
                "SELECT result,receipt FROM replay WHERE actor=? AND mutation=?",
                [actor, mutation],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(internal)?;
        row.map(|(body, receipt)| Ok((jsjson::parse(&body).map_err(internal)?, receipt)))
            .transpose()
    }

    fn put(
        &mut self,
        actor: &str,
        mutation: &str,
        result: &Value,
        receipt: Option<&str>,
    ) -> Result<(), RpcError> {
        let body = jsjson::stringify(result).map_err(internal)?;
        self.connection()?
            .execute(
                "INSERT OR REPLACE INTO replay VALUES (?,?,?,?)",
                params![actor, mutation, body, receipt],
            )
            .map_err(internal)?;
        Ok(())
    }
}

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
        "grok"=>"Grok Build runs on the host. Phone access depends on Remote Control already being enabled and paired. Cyberdeck cannot verify the phone link.".into(),
        "antigravity"=>"Launched with Antigravity Remote Control; open it from your phone or another device via the link printed at startup. The broker does not observe the link itself.".into(),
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
    pub(super) fn record(&self, p: &Value, result: &Value, receipt: Option<&str>) {
        if let Some(mutation) = p["mutationId"].as_str() {
            let mut store = self.replays.lock();
            if let Err(error) = store.put(text(&p["actorSessionId"]), mutation, result, receipt) {
                // Publication may have already launched a peer. Preserve this
                // reply and fail closed on future mutation lookups.
                store.failed = true;
                tracing::error!(%error, "Peer replay storage unavailable");
            }
        }
    }

    pub(super) fn replay(&self, p: &Value) -> Result<Option<Value>, RpcError> {
        let Some(mutation) = p["mutationId"].as_str() else {
            return Ok(None);
        };
        let cached = self
            .replays
            .lock()
            .get(text(&p["actorSessionId"]), mutation)?;
        let (mut result, receipt) = if let Some(cached) = cached {
            cached
        } else {
            let bindings = self.shared.bindings.lock().list().map_err(store_error)?;
            let Some(b) = bindings.iter().find(|b| {
                b["createdBy"]["sessionId"] == p["actorSessionId"]
                    && b["createdBy"]["mutationId"] == mutation
            }) else {
                return Ok(None);
            };
            let session = self.runtime.session(text(&b["sessionId"]))?;
            let result = created(b, session.as_deref(), p, true);
            let receipt = b["initialInstructionId"].as_str();
            self.record(p, &result, receipt);
            (result, receipt.map(str::to_owned))
        };
        if let Some(id) = receipt {
            result["brief"] = self.brief_state(text(&result["sessionId"]), &id);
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

#[test]
fn private_replay_spills_and_keys_by_exact_creator_and_mutation() {
    let mut store = Replays::default();
    let first = json!({"outcome":"CREATED","sessionId":"peer"});
    store.put("one", "key", &first, Some("receipt")).unwrap();
    let failed = json!({"outcome":"LAUNCH_FAILED","reason":"x".repeat(8192)});
    for n in 0..256 {
        store.put("two", &n.to_string(), &failed, None).unwrap();
    }
    let db = store.connection().unwrap();
    let pragma = |query| db.query_row(query, [], |row| row.get::<_, i64>(0)).unwrap();
    let budget = -pragma("PRAGMA cache_size") * 1024;
    assert_eq!(budget, 512 * 1024);
    assert!(pragma("PRAGMA page_count") * pragma("PRAGMA page_size") > 4 * budget);
    assert_eq!(
        pragma("SELECT sqlite_compileoption_used('TEMP_STORE=1')"),
        1
    );
    assert_eq!(store.get("two", "key").unwrap(), None);
    assert_eq!(store.get("one", "Key").unwrap(), None);
    assert_eq!(
        store.get("one", "key").unwrap(),
        Some((first, Some("receipt".into())))
    );
    assert_eq!(store.get("two", "0").unwrap(), Some((failed, None)));
}
