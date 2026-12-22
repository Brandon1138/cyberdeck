use super::live::*;

fn response(mut base: Value, code: &str, detail: &str, modal: Option<&Value>) -> Value {
    base["code"] = code.into();
    if let Some(d) = modal {
        base["modal"] = d.clone()
    }
    if !detail.is_empty() {
        base["detail"] = detail.into()
    }
    base
}

impl Live {
    fn policy_denial(
        &self,
        r: &Value,
        d: &Value,
        answer: &str,
    ) -> Result<Option<String>, RpcError> {
        let kind = text(&d["kind"]);
        if !matches!(
            kind,
            "workspace-trust" | "hook-review" | "mcp-approval" | "plan-confirm"
        ) {
            return Ok(Some(format!(
                "Modal kind {kind} is never answerable by policy; it stays with the operator"
            )));
        }
        if kind == "hook-review" && answer != "continue-without-hooks" {
            return Ok(Some("A hook-review prompt is answerable only with continue-without-hooks; every other answer stays with the operator".into()));
        }
        let Some(root) =
            super::workspace::primary(text(&r["cwd"])).and_then(|path| path.canonicalize().ok())
        else {
            return Ok(Some(
                "Worker cwd does not resolve to a Git repository, so no grant can cover it".into(),
            ));
        };
        let root = root.to_string_lossy();
        if kind == "workspace-trust"
            && answer == "trust"
            && matches!(text(&r["provider"]), "claude" | "codex")
        {
            if r["executor"] == "orbstack-container"
                || crate::methods::sessions::core::wire::trust_root(text(&r["cwd"])).as_deref()
                    != Some(root.as_ref())
            {
                return Ok(Some("Folder trust requires the exact private checkout with no local provider settings or hooks. Inspect this folder as the operator.".into()));
            }
        }
        Ok((!self.modal_granted(&root)?).then(||format!("No operator modal-answer grant covers {root}. The operator can review it with `cyberdeck modal-answers status --root <primary-repository>`.")))
    }

    pub(crate) fn answer_worker(&self, p: &Value, auth: &Value) -> MethodResult {
        self.answer_dialog(p, Some(auth))
    }
    pub(super) fn answer_orchestrator(&self, p: &Value) -> MethodResult {
        self.answer_dialog(p, None)
    }
    fn answer_dialog(&self, p: &Value, auth: Option<&Value>) -> MethodResult {
        let peer = auth.is_none();
        let id = text(if peer {
            &p["targetSessionId"]
        } else {
            &p["workerId"]
        });
        let actor = text(&p["actorSessionId"]);
        let answer = text(&p["answer"]);
        let base = if peer {
            json!({"targetSessionId":id})
        } else {
            json!({"action":"answer_modal","workerId":id})
        };
        let fail = |code: &str, detail: &str, d: Option<&Value>| {
            Ok(response(base.clone(), code, detail, d))
        };
        let denied = |reason: &str| fail("DENIED", reason, None);
        let Some(r) = self.get(id) else {
            return if peer {
                denied("Actor or target session is missing")
            } else {
                fail(
                    "MODAL_NOT_PRESENT",
                    "No broker session remains for this worker, so no dialog can be on its screen",
                    None,
                )
            };
        };
        if peer {
            if self.get(actor).is_none() {
                return denied("Actor or target session is missing");
            }
            let Ok(b) = self.require(actor, true) else {
                return denied("Actor is not an active bound orchestrator");
            };
            if r["kind"] != "orchestrator"
                || self.binding(id)?.is_none()
                || !allows(&b, "thread.enqueue", &r["cwd"])
            {
                return denied("Target is outside this orchestrator's input grant");
            }
            if !active_orc(&r) {
                return fail("MODAL_NOT_PRESENT", "Target is terminal", None);
            }
        }
        let truth = self.core.worker_truth(id).unwrap_or_default();
        let d = &truth["modal"];
        if truth["state"] != "blocked-modal" || !d.is_object() {
            let detail = if peer {
                String::new()
            } else if truth.is_null() {
                "This broker holds no runtime for the worker, so no modal can be observed".into()
            } else {
                format!(
                    "Worker state is {}; nothing is blocked on a prompt",
                    text(&truth["state"])
                )
            };
            return fail("MODAL_NOT_PRESENT", &detail, None);
        }
        let worker_detail = |s: &'static str| if peer { "" } else { s };
        if d["kind"] == "unknown" || array(&d["answers"]).is_empty() {
            return fail(
                "MODAL_UNRECOGNIZED",
                worker_detail(
                    "The blocking prompt matches no known dialog, so it is unanswerable by construction",
                ),
                Some(d),
            );
        }
        if d["fingerprint"] != p["fingerprint"] {
            return fail(
                "MODAL_MISMATCH",
                worker_detail(
                    "The dialog changed since this fingerprint was read; decide again from the current descriptor",
                ),
                Some(d),
            );
        }
        if peer && !array(&d["answers"]).iter().any(|a| a["id"] == answer) {
            return fail("MODAL_ANSWER_UNSUPPORTED", "", Some(d));
        }
        if let Some(detail) = self.policy_denial(&r, d, answer)? {
            return fail("MODAL_POLICY_DENIED", &detail, Some(d));
        }
        let mut data = json!({"actorSessionId":actor,"targetSessionId":id,"fingerprint":p["fingerprint"],"answer":answer,"kind":d["kind"],"reason":p["reason"]});
        if peer {
            self.audit("orchestrator.modal_answer.requested", id, data.clone())?;
        } else if d["kind"] == "workspace-trust" {
            let mut request = data.clone();
            request["provider"] = r["provider"].clone();
            request["cwd"] = r["cwd"].clone();
            request["method"] = "answer_modal".into();
            self.audit("workspace.trust.requested", id, request)?;
        }
        let attempt = OrchestratorStore::with_binding_authority(&self.shared.ctx.state_dir, || {
            if let Some(auth) = auth {
                let current = self.authorize_worker(p)?;
                if current.get("code").is_some() {
                    return Ok(current);
                }
                if current["version"] != auth["version"]
                    || current["controller"] != auth["controller"]
                {
                    return fail(
                        "OWNERSHIP_LOST",
                        "Worker lease changed during modal authorization",
                        None,
                    );
                }
            }
            if self
                .require(actor, peer)
                .ok()
                .is_none_or(|b| !allows(&b, "thread.enqueue", &r["cwd"]))
                || peer && self.binding(id)?.is_none()
                || self.get(id).is_none_or(|t| {
                    t["cwd"] != r["cwd"]
                        || t["generation"] != r["generation"]
                        || t["executionState"] != "active"
                        || !t["exitCode"].is_null()
                        || peer && !active_orc(&t)
                })
            {
                return denied(if peer {
                    "Actor or target authority changed during modal checks"
                } else {
                    "Input grant changed during modal authorization"
                });
            }
            // A revocation or checkout change during authorization or audit
            // must win. The registry then re-reads the live selection under lock.
            if d["kind"] == "workspace-trust"
                && let Some(detail) = self.policy_denial(&r, d, answer)?
            {
                return fail("MODAL_POLICY_DENIED", &detail, Some(d));
            }
            match block(
                self.core
                    .registry()
                    .answer_modal(id, text(&p["fingerprint"]), answer),
            ) {
                Ok(v) => Ok(v),
                Err(e) if !peer => denied(&e.message),
                Err(e) => Err(rpc(e)),
            }
        })
        .map_err(internal)??;
        if attempt.get("code").is_some() {
            return Ok(attempt);
        }
        let status = text(&attempt["status"]);
        let code = match status {
            "pressed" if peer => "PRESSED",
            "pressed" => "MODAL_ANSWERED",
            "no-modal" => "MODAL_NOT_PRESENT",
            "unrecognized" => "MODAL_UNRECOGNIZED",
            "fingerprint-mismatch" => "MODAL_MISMATCH",
            _ => "MODAL_ANSWER_UNSUPPORTED",
        };
        let mut out = response(base, code, "", None);
        if let Some(auth) = auth {
            if status == "pressed" {
                self.modal_audit(p, &auth["controller"], &attempt["descriptor"])?;
                out["lifecycle"] = auth["lifecycle"].clone();
                out["answer"] = answer.into();
                out["detail"] = format!(
                    "Pressed \"{}\" at the {} prompt",
                    text(&attempt["answer"]["label"]),
                    text(&d["kind"])
                )
                .into();
            } else {
                out["detail"]=match status{
                    "no-modal"=>"The prompt cleared before the answer landed; nothing was pressed",
                    "fingerprint-mismatch"=>"The dialog changed since this fingerprint was read; decide again from the current descriptor",
                    "unrecognized"=>"The blocking prompt matches no known dialog, so it is unanswerable by construction",
                    _=>"The requested answer is not offered by this dialog",
                }.into()
            }
            if let Some(d) = attempt.get("descriptor") {
                out["modal"] = d.clone();
            }
        } else {
            data["status"] = status.into();
            merge(&mut out, attempt);
            if self
                .audit("orchestrator.modal_answer.result", id, data)
                .is_err()
            {
                out["warnings"] = json!([
                    "The modal answer result could not be journaled; inspect the current prompt before retrying"
                ])
            }
        }
        Ok(out)
    }
}
