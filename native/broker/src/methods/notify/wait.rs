use super::*;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub(super) struct Ticket {
    actor: String,
    id: String,
    started: i64,
    deadline: i64,
    timeout: u64,
    intervention: bool,
}
fn timeout(stage: &str, ms: u64) -> RpcError {
    RpcError::new(
        "CONTROL_PLANE_TIMEOUT",
        format!(
            "{stage} exceeded {ms}ms; outcome unknown. Reconcile durable state before retrying a mutation."
        ),
    )
}
const STAGE: &str = "Worker wait (including admission and collection)";

struct Batch {
    results: Vec<Value>,
    settled: bool,
    intervention: Option<Value>,
    served_ms: u64,
}

impl Feed {
    fn check(&self, p: &Value) -> Result<String> {
        let sources = self.sources();
        let b = sources
            .model
            .feed_wait_binding(text(&p["actorSessionId"]))?;
        for target in rows(&p["targets"]) {
            let worker = sources.model.feed_session(text(&target["sessionId"]))?;
            if !Agents::feed_allows(&b, "thread.read", None, &worker["cwd"]) {
                return Err(RpcError::new(
                    "CAPABILITY_DENIED",
                    "thread.read is outside this orchestrator's grant",
                ));
            }
        }
        Ok(Agents::feed_controller(&b))
    }
    fn open_ticket(&self, p: &Value, start: i64, now: i64) -> Result<(Ticket, bool)> {
        let mut tickets = self.tickets.lock();
        tickets.retain(|_, t| t.deadline + 60_000 >= now);
        if let Some(id) = p["waitId"].as_str()
            && let Some(t) = tickets.get(id)
        {
            if t.actor != p["actorSessionId"] {
                return Err(RpcError::new(
                    "ACTOR_NOT_AUTHORIZED",
                    format!("Wait {id} belongs to another orchestrator"),
                ));
            }
            return Ok((t.clone(), true));
        }
        drop(tickets);
        let seconds = num(&p["timeoutSeconds"]);
        Ok((
            Ticket {
                actor: text(&p["actorSessionId"]).into(),
                id: self.clock.id(),
                started: start,
                deadline: start + seconds as i64 * 1000,
                timeout: seconds,
                intervention: p["settleOnIntervention"] == true,
            },
            false,
        ))
    }

    fn interventions(&self, p: &Value) -> Result<Option<Value>> {
        let sources = self.sources();
        let matches = sources.model.feed_interventions(rows(&p["targets"]))?;
        let mut events = matches.iter();
        let page: Vec<_> = events
            .by_ref()
            .take(16)
            .map(|e| {
                select(
                    e,
                    &[
                        "eventId",
                        "workerId",
                        "taskId",
                        "waveId",
                        "sequence",
                        "kind",
                        "severity",
                        "summary",
                        "continuation",
                        "recommendedAction",
                        "timestamp",
                    ],
                )
            })
            .collect();
        Ok((!page.is_empty()).then(|| json!({"events":page,"truncated":events.next().is_some()})))
    }

    fn consume(&self, p: &Value, results: &[Value], cid: &str, deadline: Instant) {
        let requested: HashMap<_, _> = rows(&p["targets"])
            .iter()
            .map(|t| (text(&t["sessionId"]), num(&t["completionTarget"])))
            .collect();
        let mut keys = vec![];
        for result in results {
            let id = text(&result["sessionId"]);
            if result["status"] == "completed"
                && let Some(turn) = requested.get(id)
            {
                keys.push(format!("settled:{id}:{turn}"));
            }
            if result["truth"]["terminal"] == true {
                keys.push(format!("settled:{id}:terminal"));
            }
        }
        if keys.is_empty() {
            return;
        }
        for key in keys {
            if Instant::now() >= deadline {
                return;
            }
            let Ok(mut inbox) = self.inbox() else { return };
            // A cold or invalidated store can take longer than the entire
            // remaining RPC budget to replay on the blocking executor.
            if Instant::now() >= deadline {
                return;
            }
            if let Ok(true) = inbox.consume(self.clock(), cid, &key, deadline) {
                self.changed(&inbox, cid);
            }
        }
    }

    pub(super) async fn wait(self: Arc<Self>, p: Value) -> MethodResult {
        let start = Instant::now();
        let now = now_ms();
        let budget = 1000 * num(&p["timeoutSeconds"]).min(90);
        let deadline = start + Duration::from_millis(budget + 250);
        let p = Arc::new(p);
        let work = self.wait_segment(p, now, budget, deadline);
        tokio::time::timeout_at(deadline.into(), work)
            .await
            .map_err(|_| timeout(STAGE, budget + 250))?
    }

    async fn wait_segment(
        self: Arc<Self>,
        p: Arc<Value>,
        wall: i64,
        budget: u64,
        deadline: Instant,
    ) -> MethodResult {
        let admission_end = deadline - Duration::from_millis(250);
        let feed = self.clone();
        let actor = text(&p["actorSessionId"]).to_owned();
        let admission =
            tokio::task::spawn_blocking(move || feed.sources().model.feed_binding(&actor, false));
        tokio::time::timeout_at(admission_end.into(), admission)
            .await
            .map_err(|_| timeout("Worker wait admission", budget))?
            .map_err(internal)??;
        let feed = self.clone();
        let input = p.clone();
        let left = admission_end
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        let lookup = tokio::task::spawn_blocking(move || {
            feed.check(&input)?;
            let now = now_ms();
            let (ticket, resumed) = feed.open_ticket(&input, wall, now)?;
            let remaining = (ticket.deadline - now).max(0);
            let segment = remaining.min((budget as i64 - (now - wall)).max(0)) as u64;
            let poll = ticket.intervention && remaining > 0;
            Ok::<_, RpcError>((ticket, resumed, segment, poll))
        });
        let (ticket, resumed, segment, poll) =
            tokio::time::timeout_at(admission_end.into(), lookup)
                .await
                .map_err(|_| timeout("Worker wait binding lookup", left))?
                .map_err(internal)??;
        // Subscribe before the first snapshot so a settlement racing it is
        // either in that snapshot or already queued. Ordinary waits never poll.
        let mut updates = self.updates.subscribe();
        let start = Instant::now();
        let mut served = if poll { 0 } else { segment };
        let batch = loop {
            let input = p.clone();
            let feed = self.clone();
            let slice = start + Duration::from_millis(served);
            let current =
                tokio::task::spawn_blocking(move || feed.sample(&input, slice, deadline, poll))
                    .await
                    .map_err(internal)??;
            if let Some(mut batch) = current {
                if batch.settled || batch.intervention.is_some() || served >= segment {
                    batch.served_ms = served;
                    break batch;
                }
                served = (served + 100).min(segment);
            }
            let at = start + Duration::from_millis(served);
            // A lagged subscriber takes another full snapshot. Other
            // sessions' updates do not cause any reads of these targets.
            while Instant::now() < at {
                match tokio::time::timeout_at(at.into(), updates.recv()).await {
                    Ok(Ok(id))
                        if !rows(&p["targets"])
                            .iter()
                            .any(|t| t["sessionId"] == id.as_ref()) => {}
                    _ => break,
                }
            }
        };
        let feed = self.clone();
        let actor = ticket.actor.clone();
        let (batch, wave) = tokio::task::spawn_blocking(move || {
            let mut batch = batch;
            let wave = feed.scout_wave(&mut batch.results);
            let _permit = feed.mutation_permit(&actor)?;
            feed.serialized(|| {
                feed.sources().model.feed_binding(&actor, true)?;
                let cid = feed.check(&p)?;
                if Instant::now() >= deadline {
                    return Err(timeout(STAGE, budget + 250));
                }
                feed.consume(&p, &batch.results, &cid, deadline);
                Ok((batch, wave))
            })
        })
        .await
        .map_err(internal)??;
        // Publish tickets only on the awaiting task. A detached blocking
        // worker cannot change a timed-out caller's resume state.
        if Instant::now() >= deadline {
            return Err(timeout(STAGE, budget + 250));
        }
        Ok(self.envelope(ticket, resumed, batch, wave))
    }

    fn sample(
        &self,
        p: &Value,
        slice: Instant,
        deadline: Instant,
        poll: bool,
    ) -> Result<Option<Batch>> {
        let sources = self.sources();
        let targets = rows(&p["targets"]);
        let limit = num(&p["maxResultChars"]) as usize;
        let mut results = targets
            .iter()
            .map(|t| {
                self.result(
                    &sources.model,
                    text(&t["sessionId"]),
                    num(&t["completionTarget"]),
                    limit,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        let settled = results
            .iter()
            .all(|r| !matches!(text(&r["status"]), "waiting" | "working"));
        let now = Instant::now();
        if !settled && now < slice {
            return Ok(None);
        }
        // Only a finished batch or a completed intervention slice is delivered.
        if now < deadline {
            for (r, t) in results.iter_mut().zip(targets) {
                self.deliver(r, num(&t["completionTarget"]), "fresh");
            }
        }
        let intervention = if poll && !settled {
            self.interventions(p)?
        } else {
            None
        };
        Ok(Some(Batch {
            results,
            settled,
            intervention,
            served_ms: 0,
        }))
    }

    fn envelope(&self, ticket: Ticket, resumed: bool, batch: Batch, wave: Option<Value>) -> Value {
        let now = now_ms();
        let remaining = (ticket.deadline - now).max(0);
        let state = if batch.intervention.is_some() {
            "intervention-required"
        } else if batch.settled {
            "settled"
        } else if remaining == 0 {
            "timed-out"
        } else {
            "incomplete"
        };
        let mut envelope = json!({
            "waitId":ticket.id,"state":state,"resumed":resumed,"timeoutSeconds":ticket.timeout,
            "elapsedSeconds":(now-ticket.started+500)/1000,"remainingSeconds":(remaining+500)/1000,
            "segmentSeconds":(batch.served_ms+500)/1000
        });
        if state == "incomplete" {
            envelope["resume"] = json!({"tool":"cyberdeck_workers_wait","waitId":ticket.id,
                "reason":"transport segment ended; the logical wait is still open. Call again with this waitId and the same targets."});
            self.tickets.lock().insert(ticket.id.clone(), ticket);
        } else {
            self.tickets.lock().remove(&ticket.id);
        }
        let mut output =
            json!({"timedOut":matches!(state,"timed-out"|"incomplete"),"results":batch.results});
        if let Some(summary) = batch.intervention {
            output["intervention"] = summary;
        }
        if let Some(digest) = wave {
            output["scoutWave"] = digest;
        }
        output["wait"] = envelope;
        output
    }
}

#[test]
fn intervention_query_stops_after_seventeenth_match_in_stable_order() {
    let root = tempfile::tempdir().unwrap();
    let feed = Feed::open(root.path());
    let history = crate::projection::sessions::history::History::new().unwrap();
    for n in 0..18 {
        let id = format!("event-{n}");
        let worker = if n % 2 == 0 { "a" } else { "b" };
        let body = if n == 17 {
            "invalid".into()
        } else {
            jsjson::stringify(&json!({"eventId":id,"ordinal":n/2+1,"workerId":worker,"kind":"EXCEPTION","state":"active"})).unwrap()
        };
        history.db.execute("INSERT INTO events(id,ordinal,worker,active,pinned,kind,feed) VALUES(?,?,?,1,1,'EXCEPTION',?)", rusqlite::params![id,n/2+1,worker,body]).unwrap();
    }
    feed.shared.seed_replay(history);
    let p = json!({"targets":[{"sessionId":"a"},{"sessionId":"b"}]});
    let result = feed.interventions(&p).unwrap().unwrap();
    assert_eq!(result["truncated"], true);
    assert_eq!(rows(&result["events"]).len(), 16);
    for (n, item) in rows(&result["events"]).iter().enumerate() {
        assert_eq!(item["eventId"], format!("event-{n}"));
    }
}
