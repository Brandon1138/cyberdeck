use super::*;

fn hash(p: &Value, c: &Value, mode: &str, correlation: &str) -> Result<String, RpcError> {
    hash_json(
        &json!({"correlationId":correlation,"workerId":p["workerId"],
        "requestedBy":{"controllerId":c["controllerId"],"familyId":c["familyId"],"scope":c["scope"]},
        "focus":p["focus"],"question":p["question"],"mode":mode}),
    )
}

impl Context<'_> {
    pub(super) fn checkpoint(
        &mut self,
        p: &Value,
        auth: Option<&Value>,
        correlation: &str,
    ) -> MethodResult {
        let id = text(&p["workerId"]);
        let actor = text(&p["actorSessionId"]);
        let (c, mode, prefix) = if let Some(a) = auth {
            (
                a["controller"].clone(),
                if p["decisionGate"] == true {
                    "decision-gate"
                } else {
                    "non-blocking"
                },
                "checkpoint",
            )
        } else {
            let record = self.session(id).ok_or_else(|| {
                RpcError::new("SESSION_NOT_FOUND", format!("Session {id} was not found"))
            })?;
            if record["kind"].as_str().is_some_and(|k| k != "worker") {
                return Err(RpcError::new(
                    "WORKER_ROLE_REQUIRED",
                    format!("Session {id} is not a worker"),
                ));
            }
            let owner = self.binding(actor)?.ok_or_else(|| {
                RpcError::new("ACTOR_NOT_AUTHORIZED", "Actor is not a bound orchestrator")
            })?;
            if record["parentSessionId"] != actor {
                return Err(RpcError::new(
                    "CAPABILITY_DENIED",
                    "Worker is not owned by requesting orchestrator",
                ));
            }
            let c = controller(&owner);
            if !self.state().subjects.contains_key(id) {
                let mut input = registration::input_for(record, Some(&c));
                input["mutationId"] = format!("worker-reporting:register:{id}").into();
                input["actor"] = c.clone();
                input["controller"] = c.clone();
                input["lifecycle"] = if record["attentionState"] == "needs-input" {
                    "waiting"
                } else {
                    "working"
                }
                .into();
                input["reason"] = "register worker reporting channel".into();
                let result = self.register(&input)?;
                self.capture(&c, &result);
            }
            (c, text(&p["mode"]), "worker-checkpoint")
        };
        let s = self
            .subject(id)
            .ok_or_else(|| internal("SUBJECT_NOT_FOUND"))?;
        let lease = &s["lease"];
        let held = lease["controller"]["controllerId"]
            .as_str()
            .ok_or_else(|| {
                RpcError::new(
                    "OWNERSHIP_LOST",
                    format!(
                        "Worker {id} has no current controller; acquire or adopt control explicitly"
                    ),
                )
            })?;
        let token=self.credential(held,id).filter(|v|v.version==num(&lease["version"])&&lease["state"]=="active"&&millis(text(&lease["expiresAt"]))>millis(&self.now()))
            .ok_or_else(||RpcError::new("OWNERSHIP_LOST",format!("Broker holds no current reporting credential for worker {id}; acquire or adopt control explicitly")))?;
        if c["controllerId"] != held || auth.is_some_and(|a| a["version"] != lease["version"]) {
            return Err(RpcError::new(
                "OWNERSHIP_LOST",
                "Worker coordination lease belongs to another controller",
            ));
        }
        let mutation = format!("{prefix}:{id}:{correlation}");
        let m = Mutation {
            id: &mutation,
            op: "checkpoint-request",
            actor: &c,
            reason: mode,
        };
        let digest = hash(p, &c, mode, correlation)?;
        let check = |row: &Value| -> Result<(), RpcError> {
            if row["workerId"] != id
                || row["correlationId"] != correlation
                || row["requestHash"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or(hash(
                        row,
                        &row["requestedBy"],
                        text(&row["mode"]),
                        correlation,
                    )?)
                    != digest
            {
                return Err(RpcError::new(
                    "CHECKPOINT_IDENTITY_COLLISION",
                    format!("checkpoint ({id}, {correlation}) collides with a different request"),
                ));
            }
            Ok(())
        };
        if let Some(receipt) = self.receipt(m.id, m.op)? {
            check(&receipt["result"])?;
            return Ok(json!({"checkpoint":receipt["result"],"replay":true}));
        }
        let now = self.now();
        if let Some(code) = self.auth_code(&s, &c, &token.token, Some(token.version), &now) {
            return Err(RpcError::new(code, auth_message(code, &s)));
        }
        let mut next = renewed(&s, &now);
        if let Some(previous) = self
            .state()
            .checkpoints
            .get(&format!("{id}\0{correlation}"))
            .cloned()
        {
            check(&previous)?;
            let l = self.connected(&c, &now, "idempotent checkpoint request");
            self.persist(
                m.id,
                m.op,
                &previous,
                json!({"subjects":[next],"liveness":[l]}),
                None,
            )?;
            return Ok(json!({"checkpoint":previous,"replay":true}));
        }
        let mut row = json!({"schemaVersion":1,"correlationId":correlation,"workerId":id,"requestHash":digest,"controllerLeaseVersion":lease["version"],"requestedBy":c});
        extend(&mut row, p, &["focus", "question"]);
        row["mode"] = mode.into();
        row["state"] = "pending".into();
        row["requestedAt"] = now.clone().into();
        if mode == "decision-gate" {
            next["decisionGate"] = json!({"state":mode,"correlationId":correlation,"pausedAt":now})
        }
        let observation = self.connected(&c, &now, "authenticated checkpoint request");
        let audit = self.audit(&m, Some(&s), &next, "REQUESTED");
        self.persist(m.id,m.op,&row,json!({"subjects":[next],"checkpoints":[row],"liveness":[observation],"audits":[audit]}),None)?;
        Ok(json!({"checkpoint":row,"replay":false}))
    }
}

impl Live {
    pub(crate) fn checkpoint(&self, p: &Value, auth: Option<&Value>) -> MethodResult {
        let id = text(&p["workerId"]);
        let correlation = p["correlationId"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(live::uuid);
        let records = self.get(id).map(Arc::new).into_iter().collect();
        let result = Service::new(self.shared.clone())
            .run(records, |cx| cx.checkpoint(p, auth, &correlation))?;
        let row = &result["checkpoint"];
        let gate = row["mode"] == "decision-gate";
        let mut lines = vec![if auth.is_some() {
            format!(
                "Cyberdeck checkpoint request {correlation}{}.",
                if gate { " (decision gate)" } else { "" }
            )
        } else {
            format!("Cyberdeck checkpoint {correlation}.")
        }];
        if let Some(f) = p["focus"].as_str() {
            lines.push(format!("Focus: {f}"))
        }
        if let Some(q) = p["question"].as_str() {
            lines.push(format!("Question: {q}"))
        }
        let mut input = json!({"actorSessionId":p["actorSessionId"],"targetSessionId":id});
        let Some(a) = auth else {
            lines.push(format!("Respond next turn with cyberdeck_respond_checkpoint or: cyberdeck event submit --worker {id} --kind CHECKPOINT --checkpoint-correlation-id {correlation} --summary <response> --continuation continuing --event-id <stable-id>."));
            let bytes = Sha256::digest(
                jsjson::node_utf8(&format!("checkpoint:{id}:{correlation}")).as_bytes(),
            );
            let mut raw = [0; 16];
            raw.copy_from_slice(&bytes[..16]);
            raw[6] = 0x40 | (raw[6] & 15);
            raw[8] = 0x80 | (raw[8] & 63);
            input["messageId"] = Uuid::from_bytes(raw).to_string().into();
            input["message"] = lines.join(" ").into();
            self.feed.enqueue_instruction(&input)?;
            return Ok(row.clone());
        };
        let replay = result["replay"] == true;
        let status = if replay {
            "deferred"
        } else {
            lines.push(format!("Answer at your next turn boundary with a CHECKPOINT event carrying checkpointCorrelationId {correlation}. Do not cancel or restart your current task."));
            if gate {
                lines.push("Pause before the next irreversible step and wait for the orchestrator's decision.".into())
            }
            input["message"] = lines.join("\n").into();
            self.feed
                .enqueue_instruction(&input)
                .as_ref()
                .map(delivery)
                .unwrap_or("unavailable")
        };
        Ok(
            json!({"action":"request_checkpoint","workerId":id,"code":if replay{"CHECKPOINT_REPLAY"}else{"CHECKPOINT_REQUESTED"},
            "lifecycle":a["lifecycle"],"correlationId":correlation,"checkpointMode":row["mode"],"delivery":status,
            "detail":if gate{"Worker must pause at its next turn boundary and wait for a decision"}else{"Worker answers at its next turn boundary; the current task is not cancelled"}}),
        )
    }
}
