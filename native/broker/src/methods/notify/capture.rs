//! Capture never consumes a turn or marks a worker event resolved.
use super::*;

pub(super) fn find<'a>(items: &'a Value, id: &str) -> Option<&'a Value> {
    rows(items).iter().find(|r| r["sessionId"] == id)
}
pub(super) fn inherited(old: &Value, statement: &Value, kind: &str) -> Value {
    let mut points = Vec::new();
    for p in rows(&old["coverage"][kind]) {
        let id = text(&p["sessionId"]);
        let Some(new) = find(&statement["targets"], id) else {
            continue;
        };
        let mut point = p.clone();
        if find(&old["statement"]["targets"], id)
            .is_none_or(|t| t["completionTarget"] != new["completionTarget"])
        {
            point["completionTurn"] = json!(0);
        }
        points.push(point);
    }
    Value::Array(points)
}

pub(super) fn merge(prior: &Value, received: &Value, newer: bool) -> Value {
    let mut result = rows(prior).to_vec();
    for p in rows(received) {
        if let Some(previous) = result.iter_mut().find(|r| r["sessionId"] == p["sessionId"]) {
            for k in ["eventOrdinal", "completionTurn"] {
                previous[k] = json!(num(&previous[k]).max(num(&p[k])));
            }
            if newer {
                previous["truthKey"] = p["truthKey"].clone();
            }
        } else {
            result.push(p.clone());
        }
    }
    Value::Array(result)
}

impl Feed {
    pub(super) fn capture(&self, record: &Value, binding: &Value, limit: usize) -> MethodResult {
        let sources = self.sources();
        let model = &sources.model;
        let mut captured = vec![];
        let mut received = vec![];
        let mut workers = vec![];
        let mut gaps = vec![];
        let mut signals = vec![];
        let mut budget = 50;
        for target in rows(&record["statement"]["targets"]) {
            let id = text(&target["sessionId"]);
            let turn = num(&target["completionTarget"]);
            let consumed = find(&record["coverage"]["consumed"], id).unwrap_or(&Value::Null);
            let prior = find(&record["coverage"]["captured"], id).unwrap_or(&Value::Null);
            let auth = find(&record["authorities"], id)
                .ok_or_else(|| internal("Missing wait authority"))?;
            let ledger = self.ledger(id)?;
            let truth = match model.feed_session(id) {
                Ok(worker) => Some(self.observed_truth(worker)?),
                Err(e) if e.code == "SESSION_NOT_FOUND" => None,
                Err(e) => return Err(e),
            };
            let supervision = if truth.is_none() {
                "worker-missing"
            } else if model.feed_held(binding, id)? == auth["leaseVersion"].as_u64() {
                "held"
            } else {
                "lost"
            };
            if supervision != "held" {
                gaps.push(json!({"sessionId":id,"reason":if supervision=="lost"{"supervision-lost"}else{"worker-missing"}}));
            }
            let completion = rows(&ledger["turns"])
                .iter()
                .find(|t| num(&t["data"]["turnNumber"]) == turn);
            let completed =
                num(&prior["completionTurn"]).max(if num(&ledger["completedTurns"]) >= turn {
                    turn
                } else {
                    0
                });
            let unseen = completed > num(&consumed["completionTurn"]);
            let missing = unseen && completion.is_none();
            if missing {
                gaps.push(json!({"sessionId":id,"reason":"completion-unavailable"}));
            }
            let cursor = num(&consumed["eventOrdinal"]);
            let mut last = prior["eventOrdinal"].as_u64().unwrap_or(cursor);
            let mut reports = vec![];
            let mut intervention = false;
            let mut blocked = false;
            let mut scanned = cursor;
            let mut count = 0;
            if supervision == "held" {
                for e in sources.events()?.iter().filter(|e| e["workerId"] == id) {
                    let ordinal = num(&e["ordinal"]);
                    last = last.max(ordinal);
                    if ordinal <= cursor || count >= 1000 {
                        continue;
                    }
                    count += 1;
                    scanned = ordinal;
                    if budget > 0 && count <= 50 {
                        let mut report = select(
                            e,
                            &[
                                "eventId",
                                "ordinal",
                                "workerId",
                                "kind",
                                "severity",
                                "interventionRequired",
                            ],
                        );
                        report["summary"] = json!(prefix(text(&e["summary"]), 512));
                        extend(&mut report, e, &["continuation", "state"]);
                        reports.push(report);
                        budget -= 1;
                    }
                    if e["state"] == "active" {
                        intervention |=
                            e["interventionRequired"] == true || e["kind"] == "DECISION_REQUEST";
                        blocked |= e["continuation"] != "continuing";
                    }
                }
            }
            signals.push(json!({"sessionId":id,"intervention":intervention,"blocked":blocked,"backlog":supervision=="held" && count==1000 && scanned<last}));
            let mut semantics = json!({"supervision":supervision});
            if let Some(t) = &truth {
                extend(
                    &mut semantics,
                    t,
                    &["state", "terminal", "completedTurns", "pendingInstructions"],
                );
                if let Some(f) = t["modal"].get("fingerprint") {
                    semantics["modal"] = f.clone();
                }
                extend(&mut semantics, t, &["providerLimit"]);
            }
            let key = digest(&semantics)?;
            captured.push(json!({"sessionId":id,"eventOrdinal":last,"completionTurn":completed,"truthKey":key}));
            let ordinal = reports.last().map_or(cursor, |r| num(&r["ordinal"]));
            let mut view = target.clone();
            view["supervision"] = json!(supervision);
            if let Some(mut t) = truth {
                t["detail"] = json!(prefix(text(&t["detail"]), 1024));
                view["truth"] = t;
            }
            view["reports"] = Value::Array(reports);
            view["completionUnavailable"] = json!(missing);
            view["moreReports"] = json!(last > ordinal);
            if let Some(t) = completion.filter(|_| unseen) {
                let mut receipt = json!({"turn":turn,"text":prefix(text(&t["text"]),limit)});
                if let Some(data) = t.get("data") {
                    receipt["data"] = select(
                        data,
                        &[
                            "semanticTurnId",
                            "transport",
                            "outcome",
                            "provider",
                            "providerTurnId",
                        ],
                    );
                }
                view["completion"] = receipt;
            }
            received.push(json!({"sessionId":id,"eventOrdinal":ordinal,"completionTurn":if view.get("completion").is_some(){completed}else{num(&consumed["completionTurn"])},"truthKey":key}));
            workers.push(view);
        }
        let snapshot = digest(
            &json!({"epoch":record["epoch"],"captured":captured,"gaps":gaps,"signals":signals}),
        )?;
        Ok(
            json!({"captured":captured,"received":received,"workers":workers,"gaps":gaps,"signals":signals,"snapshotId":snapshot}),
        )
    }
}
