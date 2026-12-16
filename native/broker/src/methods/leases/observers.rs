use super::*;
use crate::methods::notify::Feed;

pub(super) fn feed(shared: &Shared) -> Option<Arc<Feed>> {
    shared.coordination.feed.get()?.upgrade()
}

// Held only for one journal batch. Never enqueue the entire transaction
// (receipts include credentials), or read a projection under the writer fence.
pub(super) enum Effect {
    Subject(String),
    Event(Value, Value),
    Handoff(Value),
}

impl Context<'_> {
    pub(super) fn changed(&mut self, result: &Value) {
        let mut seen = HashSet::new();
        for outcome in array(&result["outcomes"]) {
            let id = text(&outcome["subjectId"]);
            if seen.insert(id) {
                self.local.effects.push(Effect::Subject(id.into()));
            }
        }
    }

    pub(super) fn announce(&mut self, event: Value, ack: &Value) {
        if matches!(text(&ack["code"]), "accepted" | "superseded") {
            self.local.effects.push(Effect::Event(event, ack.clone()));
        }
    }
}

pub(super) fn publish(shared: &Shared, effects: Vec<Effect>) {
    let Some(feed) = feed(shared) else { return };
    for effect in effects {
        let result = match effect {
            Effect::Subject(id) => feed.sources_changed(&id),
            Effect::Event(event, ack) => feed.append_worker_notification(&event, &ack).map(drop),
            Effect::Handoff(record) => {
                feed.append_handoff_notifications(&json!({"committed":true,"handoff":record}))
            }
        };
        if let Err(e) = result {
            tracing::warn!(code=%e.code, "Committed coordination observation failed");
        }
    }
}

pub(super) fn deliver(feed: &Feed, id: &str, record: &Value) -> Value {
    match feed.enqueue_instruction(&json!({"actorSessionId":id,"targetSessionId":id,
        "messageId":record["handoffId"],"message":briefing(record)}))
    {
        Err(err) => json!({"delivery":"failed","deliveryDetail":err.message}),
        Ok(row) => match text(&row["status"]) {
            "rendered" | "acknowledged" | "completed" => json!({"delivery":"delivered"}),
            status => {
                json!({"delivery":"pending","deliveryDetail":format!("Instruction {status}; the handoff is durable and will replay through worker_events until acknowledged")})
            }
        },
    }
}

fn briefing(h: &Value) -> String {
    let roster = array(&h["manifest"]);
    let mut lines = vec![
        format!(
            "Cyberdeck handoff {}. You now hold the lease on {} worker{}.",
            text(&h["handoffId"]),
            roster.len(),
            if roster.len() == 1 { "" } else { "s" }
        ),
        format!("Directive: {}", text(&h["directive"])),
        "Adopted workers:".into(),
    ];
    for e in roster {
        let id = text(&e["workerId"]);
        let label = e["name"]
            .as_str()
            .map_or_else(|| id.to_owned(), |name| format!("{name} ({id})"));
        let previous = e["priorControllerId"].as_str().unwrap_or("operator-held");
        let suffix = e["worktreePath"]
            .as_str()
            .map_or_else(String::new, |path| format!(" · {path}"));
        lines.push(format!(
            "- {label} · {} · previously {previous}{suffix}",
            text(&e["lifecycle"])
        ));
    }
    lines.push("These leases are already yours; use cyberdeck_worker_ctl and cyberdeck_worker_events directly, without adopting again.".into());
    lines.join("\n")
}

impl Local {
    // The caller holds canonical binding authority across this verification
    // and the effect. Do not retain SQLite during the provider write.
    pub(in crate::methods) fn authorize_instruction(
        &self,
        shared: &Shared,
        owner: &str,
        id: &str,
        now: &str,
    ) -> Result<(), RpcError> {
        let lost = || RpcError::new("OWNERSHIP_LOST", "OWNERSHIP_LOST");
        let cred = self
            .credentials
            .get(&(owner.into(), id.into()))
            .ok_or_else(lost)?;
        let current = shared
            .coordination
            .locked(&shared.ctx.state_dir, shared, |journal| {
                let state = journal.state();
                let observation = state.liveness.get(owner).unwrap_or(&Value::Null);
                Ok(state.subjects.get(id).is_some_and(|s| {
                    let lease = &s["lease"];
                    lease["state"] == "active"
                        && lease["controller"]["controllerId"] == owner
                        && lease["version"] == cred.version
                        && lease["tokenHash"] == digest(&cred.token)
                        && !expired(s, observation, now)
                }))
            })
            .map_err(journal_error)?;
        current.then_some(()).ok_or_else(lost)
    }
}

#[test]
fn broken_inbox_does_not_change_the_committed_ack_or_suppress_the_next_event() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let seed = jsjson::document(include_str!(
        "../../../tests/oracles/p2-notify/expected.json"
    ))
    .unwrap();
    for path in ["sessions/catalog.jsonl", "orchestration/bindings.jsonl"] {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text(&seed["seed"][path]["body"])).unwrap();
    }
    let mut registry = MethodRegistry::for_state_mode(
        &AppPaths {
            app_state_directory: root.into(),
            broker_socket_path: root.join("unused.sock"),
        },
        None,
        true,
    )
    .unwrap();
    let service = Service::new(registry.reads(Arc::new(ReadContext {
        state_dir: root.into(),
    })));
    let worker = "00000000-0000-4000-8000-000000000001";
    let inbox = root.join("orchestration/orchestrator-notifications-v1.jsonl");
    std::fs::write(&inbox, "{}\n").unwrap();
    let send = |id: &str| {
        // TS mergeProgress always materializes structuredFacts. Supply the
        // empty object so a retry still has the same payload after coalescing.
        let p = json!({"workerId":worker,"eventId":id,"kind":"PROGRESS","summary":id,"structuredFacts":{}});
        service
            .request(SUBMIT, Document(event::parse(&p).unwrap()))
            .unwrap()
    };
    assert_eq!(send("first")["code"], "accepted");
    assert_eq!(std::fs::read_to_string(&inbox).unwrap(), "{}\n");
    std::fs::rename(&inbox, inbox.with_extension("corrupt")).unwrap();
    assert_eq!(send("first")["code"], "duplicate");
    assert!(!inbox.exists());
    assert_eq!(send("next")["code"], "accepted");
    let committed = std::fs::read_to_string(&inbox).unwrap();
    assert!(committed.contains("worker: next"), "{committed}");
    assert_eq!(send("next")["code"], "duplicate");
    assert_eq!(std::fs::read_to_string(&inbox).unwrap(), committed);
}
