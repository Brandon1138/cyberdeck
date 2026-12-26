//! An attached operator owns the composer. If the bound resident reviewed
//! recovery there, correlate its durable receipt with that native turn instead
//! of injecting a second prompt. Never infer completion from an idle pane.
use super::{
    lifecycle::{Next, at},
    *,
};
use crate::runtime::contract::WorkerTurnObservation;

/// A new operator turn can begin before the next reconciliation. Look up the
/// exact acknowledged turn rather than requiring it to remain the latest one.
pub(super) fn native_activity(
    obs: &WorkerTurnObservation,
    created: &Value,
    expected: Option<&Value>,
    ledger: impl FnOnce() -> Option<Value>,
) -> Option<Value> {
    let a = obs.native_activity_evidence.as_ref()?;
    let native = obs.native_session_id.as_deref()?;
    let latest = a["providerTurnId"].as_str()?;
    if obs.native_source_available != Some(true)
        || blank(native)
        || blank(latest)
        || a["nativeSessionId"] != native
        || at(&a["occurredAt"]) < at(created)
        || !matches!(
            (obs.native_activity.as_deref(), text(&a["kind"])),
            (Some("working"), "task_started") | (Some("idle"), "task_complete" | "turn_aborted")
        )
    {
        return None;
    }
    let Some(proof) = expected else {
        return (a["kind"] == "task_started").then(|| a.clone());
    };
    let target = proof["providerTurnId"].as_str()?;
    let aborted = latest == target && a["kind"] == "turn_aborted";
    if proof["nativeSessionId"] != native
        || blank(target)
        || (latest == target && !aborted && a["kind"] != "task_complete")
    {
        return None;
    }
    let exact = |d: &Value, timestamp: &Value| {
        let when = at(timestamp);
        d["nativeSessionId"] == native
            && d["nativeTimestampKnown"] == true
            && (if aborted {
                d["outcome"] == "cancelled"
            } else {
                d.get("outcome").is_none_or(|o| o == "completed")
            })
            && when != 0
            && when >= at(created)
            && when >= at(&proof["acknowledgedAt"])
            && when <= at(&a["occurredAt"])
            && (latest != target || when == at(&a["occurredAt"]))
    };
    let mut matching = obs.turns.iter().filter(|t| t.provider_turn_id == target);
    let time = if let Some(t) = matching.next() {
        let timestamp = json!(t.provider_occurred_at);
        if matching.next().is_some()
            || t.transport != "provider-native"
            || !exact(t.data.as_ref()?, &timestamp)
        {
            return None;
        }
        timestamp
    } else {
        let stored = ledger()?;
        let key = format!("codex:{target}");
        let mut matches = array(&stored["turns"])
            .iter()
            .chain(stored.get("lastNativeTurn"))
            .filter(|e| e["data"]["semanticTurnId"] == key)
            .map(|e| &e["data"]);
        let d = matches.next()?;
        // lastNativeTurn may repeat the canonical row. Conflicting evidence
        // for the same semantic turn never authorizes a follow-up.
        if d["transport"] != "provider-native"
            || !exact(d, &d["providerOccurredAt"])
            || matches.any(|other| {
                other["providerOccurredAt"] != d["providerOccurredAt"]
                    || other["transport"] != "provider-native"
                    || !exact(other, &other["providerOccurredAt"])
            })
        {
            return None;
        }
        d["providerOccurredAt"].clone()
    };
    let kind = if aborted {
        "turn_aborted"
    } else {
        "task_complete"
    };
    Some(json!({"kind":kind,"nativeSessionId":native,
        "providerTurnId":target,"occurredAt":time,"latest":latest == target}))
}

impl Control {
    pub(super) fn begin_foreground(&self, who: &Value, id: &str) -> Option<Value> {
        let reg = self.registry().ok()?;
        let row = reg.get(text(&who["sessionId"])).ok()??;
        // An operator may leave the terminal during a live Codex turn. The
        // native observation and receipt establish the turn, independently
        // of who currently controls the composer. This never writes input.
        if row["generation"] != who["generation"]
            || !self.runtime.owns(text(&who["sessionId"]))
            || reg.modal_open(who).ok()?
        {
            return None;
        }
        let activity = reg.foreground_activity(who, None)?;
        let now: Value = self.env.now().into();
        if activity["kind"] != "task_started"
            || blank(text(&activity["providerTurnId"]))
            || blank(text(&activity["nativeSessionId"]))
            || at(&activity["occurredAt"]) == 0
            || at(&activity["occurredAt"]) > at(&now)
        {
            return None;
        }
        Some(
            json!({"receiptId":id, "nativeSessionId":activity["nativeSessionId"],
            "providerTurnId":activity["providerTurnId"], "startedAt":activity["occurredAt"],
            "acknowledgedAt":now}),
        )
    }

    pub(super) fn foreground_receipt(&self, s: &Value) -> Result<bool> {
        let t = &s["transition"];
        let proof = &t["foregroundAdoption"];
        let id = text(&proof["receiptId"]);
        let packet = &t["packet"];
        if blank(id)
            || blank(text(&proof["nativeSessionId"]))
            || blank(text(&proof["providerTurnId"]))
            || t["reason"] != "runtime-recovery"
            || t.get("adoptionTurn").is_some()
            || t["successor"] != identity(s)
            || s["desired"] != "enabled"
            || at(&proof["startedAt"]) == 0
            || at(&proof["startedAt"]) > at(&proof["acknowledgedAt"])
            || !array(&s["continuityReceipts"]).iter().any(|r| {
                r["mutationId"] == id
                    && r["packet"] == *packet
                    && r["adoption"]["identity"] == t["successor"]
                    && r["adoption"]["packetHash"] == packet["sha256"]
                    && r["adoption"]["coverageId"] == packet["coverageId"]
            })
        {
            return Ok(false);
        }
        self.store.confirm_mutation(id).map_err(store_error)?;
        Ok(true)
    }

    pub(super) fn confirm_foreground(&self, s: &Value) -> Result<bool> {
        let proof = &s["transition"]["foregroundAdoption"];
        Ok(at(&proof["completedAt"]) > 0
            && at(&proof["completedAt"]) >= at(&proof["acknowledgedAt"])
            && self.foreground_receipt(s)?)
    }

    pub(super) fn complete_foreground(&self, s: &Value, epoch: u64) -> Result<Option<Next>> {
        let t = &s["transition"];
        let Some(proof) = t.get("foregroundAdoption") else {
            return Ok(None);
        };
        let reg = self.registry()?;
        let Some(a) = reg.foreground_activity(&t["successor"], Some(proof)) else {
            // An idle composer can appear before native completion. Do not
            // inject a second recovery turn on an incoming inbox wake.
            return Ok(Some(Next::Wait));
        };
        if !matches!(text(&a["kind"]), "task_complete" | "turn_aborted")
            || a["nativeSessionId"] != proof["nativeSessionId"]
            || a["providerTurnId"] != proof["providerTurnId"]
            || at(&a["occurredAt"]) < at(&proof["acknowledgedAt"])
            || reg.modal_open(&t["successor"])?
            || !self.foreground_receipt(s)?
        {
            return Ok(Some(Next::Wait));
        }
        if a["kind"] == "turn_aborted" {
            return Ok(Some(self.update(s, epoch, |n| {
                remove(&mut n["transition"], "foregroundAdoption");
            })?));
        }
        Ok(Some(self.update(s, epoch, |n| {
            n["transition"]["foregroundAdoption"]["completedAt"] = a["occurredAt"].clone();
            remove(&mut n["transition"], "adoptionDeferred");
            self.phase(n, "reconciling")
        })?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::contract::ObservedWorkerTurn;
    #[test]
    fn exact_foreground_result_can_precede_a_newer_prompt_but_never_an_abort_of_itself() {
        let stamp = "2026-12-15T00:00:00.222Z";
        let proof = json!({"nativeSessionId":"n","providerTurnId":"one","acknowledgedAt":stamp});
        let created = json!(stamp);
        let data = json!({"nativeSessionId":"n","nativeTimestampKnown":true});
        let mut obs = WorkerTurnObservation {
            native_session_id: Some("n".into()),
            native_source_available: Some(true),
            native_activity: Some("working".into()),
            native_activity_evidence: Some(json!({"kind":"task_started","nativeSessionId":"n",
                "providerTurnId":"two","occurredAt":"2026-12-15T00:00:00.223Z"})),
            turns: vec![ObservedWorkerTurn {
                provider_turn_id: "one".into(),
                provider_occurred_at: stamp.into(),
                transport: "provider-native".into(),
                text: "done".into(),
                data: Some(data.clone()),
            }],
            ..Default::default()
        };
        let mut ledger = data;
        ledger["semanticTurnId"] = "codex:one".into();
        ledger["transport"] = "provider-native".into();
        ledger["providerOccurredAt"] = stamp.into();
        let stored = || Some(json!({"turns":[{"data":ledger}]}));
        let resolve =
            |o: &WorkerTurnObservation| native_activity(o, &created, Some(&proof), stored);
        assert_eq!(
            native_activity(&obs, &created, None, || None).unwrap()["providerTurnId"],
            "two"
        );
        assert_eq!(resolve(&obs).unwrap()["providerTurnId"], "one");
        assert_eq!(resolve(&obs).unwrap()["latest"], false);
        let mut duplicated = obs.clone();
        duplicated.turns.push(obs.turns[0].clone());
        duplicated.turns[1].data.as_mut().unwrap()["outcome"] = "cancelled".into();
        assert!(resolve(&duplicated).is_none());
        // A contradictory native record is definitive, even with a positive ledger.
        for (field, value) in [
            ("nativeTimestampKnown", json!(false)),
            ("nativeSessionId", json!("other")),
            ("outcome", json!("cancelled")),
        ] {
            let mut other = obs.clone();
            other.turns[0].data.as_mut().unwrap()[field] = value;
            assert!(resolve(&other).is_none());
        }
        obs.turns.clear();
        assert_eq!(resolve(&obs).unwrap()["occurredAt"], stamp);
        let mut conflicting = stored().unwrap();
        conflicting["lastNativeTurn"] = conflicting["turns"][0].clone();
        assert!(
            native_activity(&obs, &created, Some(&proof), || Some(conflicting.clone())).is_some()
        );
        conflicting["lastNativeTurn"]["data"]["outcome"] = "cancelled".into();
        assert!(native_activity(&obs, &created, Some(&proof), || Some(conflicting)).is_none());
        assert!(native_activity(&obs, &created, Some(&proof), || None).is_none());
        obs.native_activity = Some("idle".into());
        obs.native_activity_evidence = Some(json!({"kind":"task_complete","nativeSessionId":"n",
            "providerTurnId":"one","occurredAt":stamp}));
        assert_eq!(resolve(&obs).unwrap()["latest"], true);
        obs.native_activity_evidence = Some(json!({"kind":"turn_aborted","nativeSessionId":"n",
            "providerTurnId":"one","occurredAt":stamp}));
        assert!(resolve(&obs).is_none());
        obs.turns.push(ObservedWorkerTurn {
            provider_turn_id: "one".into(),
            provider_occurred_at: stamp.into(),
            transport: "provider-native".into(),
            text: String::new(),
            data: Some(
                json!({"nativeSessionId":"n","nativeTimestampKnown":true,"outcome":"cancelled"}),
            ),
        });
        assert_eq!(resolve(&obs).unwrap()["kind"], "turn_aborted");
    }
}
