use super::*;
use crate::store::files;
use bytes::Bytes;
use std::io::Write;
use tokio::{sync::Mutex as Serial, task::AbortHandle};

pub(super) fn effective(r: &Value) -> Value {
    json!({"lifecycle":"worker","profile":"scout","tier":1,"provider":"cursor","model":"composer",
        "permissions":"read-only","approvalMode":"auto","providerMode":"ask","transport":"headless-stream-json",
        "leasePolicy":r["leasePolicy"].as_str().unwrap_or("expire-and-discard")})
}
pub(super) fn failure(id: &str, reason: &str) -> Error {
    Error::new(
        "SCOUT_LAUNCH_FAILED",
        format!("Scout {id} failed to launch: {reason}"),
    )
    .for_session(id)
}

const MAX: usize = 8 * 1024 * 1024;
#[derive(Default)]
pub(super) struct Supervisor {
    finalizing: AtomicBool,
    scheduled: AtomicBool,
    timer: Mutex<Option<AbortHandle>>,
    pub(super) tail: Serial<()>,
    pending: Mutex<Vec<u8>>,
    stream: Mutex<stream::Stream>,
    trace_failure: Mutex<Option<String>>,
    card: Mutex<Option<card::Card>>,
    completed: Mutex<Option<(u64, String)>>,
    accepted: AtomicBool,
    cutoff: AtomicBool,
}
fn trace(root: &Path, id: &str, bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let path = card::directory(root, id)?.join("trace.jsonl");
    let mut file = files::open_private_append_file(&path).map_err(store_err)?;
    let remaining = MAX.saturating_sub(file.metadata()?.len() as usize);
    let mut marker =
        jsjson::to_vec(&json!({"type":"cyberdeck_trace_truncated","maximumBytes":MAX}))
            .map_err(internal)?;
    marker.push(b'\n');
    let limit = remaining.saturating_sub(marker.len());
    file.write_all(&bytes[..bytes.len().min(limit)])?;
    if bytes.len() > limit {
        file.write_all(&marker[..marker.len().min(remaining)])?
    }
    files::close(file).map_err(store_err)
}
fn update(r: &mut RuntimeSession) {
    let at = now();
    r.record["updatedAt"] = at.clone().into();
    r.record["meaningfulUpdatedAt"] = at.into();
}
impl SessionCore {
    pub(super) async fn init_scout(&self, id: &str, request: &Value) -> Result<Value> {
        let dir = self.root().join("scouts").join(id);
        let cwd = PathBuf::from(text(&request["cwd"]));
        blocking(move||{
            for sub in ["","cursor-config","cursor-data","node-cache","tmp"]{
                files::ensure_private_directory(&dir.join(sub)).map_err(store_err)?;
            }
            let dir=dir.canonicalize()?;
            let cwd=cwd.canonicalize()?;
            if dir.starts_with(&cwd)||cwd.starts_with(&dir){
                return Err(internal("Scout drop box and worker worktree must not overlap"))
            }
            Ok(json!({"dropBoxPath":dir,"reportPath":dir.join("card.md"),"evidencePath":dir.join("evidence.md"),
                "tracePath":dir.join("trace.jsonl"),"transport":"headless-stream-json","canary":{"status":"pending"},"reportState":"missing"}))
        }).await
    }
    pub(super) fn supervisor(&self, id: &str) -> Arc<Supervisor> {
        self.scouts.lock().entry(id.into()).or_default().clone()
    }
    pub(super) fn cancel_scout(&self, id: &str) {
        if let Some(s) = self.scouts.lock().get(id)
            && let Some(task) = s.timer.lock().take()
        {
            task.abort()
        }
    }
    pub(super) fn scout_output(&self, r: &mut RuntimeSession, chunk: &Bytes) {
        let s = self.supervisor(r.id());
        r.activity = s.stream.lock().observe(chunk);
        {
            let mut queue = s.pending.lock();
            let n = chunk.len().min((MAX + 1).saturating_sub(queue.len()));
            queue.extend_from_slice(&chunk[..n]);
        }
        if s.scheduled.swap(true, Ordering::AcqRel) {
            return;
        }
        let core = self.owner();
        let id = r.id().to_owned();
        tokio::spawn(async move {
            let Ok(session) = core.registry().session(&id) else {
                return;
            };
            let _guard = s.tail.lock().await;
            s.scheduled.store(false, Ordering::Release);
            if !s.finalizing.load(Ordering::Acquire) {
                core.capture_scout(&session, &s, None).await
            }
        });
    }
    async fn capture_scout(&self, session: &LiveSession, s: &Supervisor, frozen: Option<Bytes>) {
        let (id, handle, accept) = {
            let r = session.lock();
            (
                r.id().to_owned(),
                r.handle.clone(),
                r.record["scout"].get("terminalState").is_none(),
            )
        };
        let bytes = std::mem::take(&mut *s.pending.lock());
        let root = self.root().to_path_buf();
        let skip = s.accepted.load(Ordering::Acquire)
            || !accept
            || frozen.is_none() && s.cutoff.load(Ordering::Acquire);
        let replay = if skip {
            None
        } else {
            frozen.or_else(|| handle.map(|h| h.snapshot()))
        };
        let outcome = blocking(move || {
            trace(&root, &id, &bytes)?;
            if skip {
                return Ok(None);
            }
            card::capture(&root, &id, &replay.unwrap_or_default())
        })
        .await;
        let card = match outcome {
            Ok(Some(c)) => c,
            Ok(None) => return,
            Err(e) => {
                *s.trace_failure.lock() = Some(e.message);
                return;
            }
        };
        let complete = card.state == "complete";
        {
            let mut r = session.lock();
            r.record["scout"]["reportState"] = card.state.into();
            r.latest_result = Some(card.body.clone());
        }
        *s.card.lock() = Some(card);
        let _ = self.registry().persist(session).await;
        let id = session.lock().id().to_owned();
        self.registry().update(&id);
        if complete
            && !s.finalizing.load(Ordering::Acquire)
            && !s.accepted.swap(true, Ordering::AcqRel)
        {
            let handle = session.lock().handle.clone();
            if let Some(h) = handle {
                let _ = h.kill(Some(nix::sys::signal::Signal::SIGTERM));
            }
        }
    }
    pub(super) fn arm_scout(&self, session: &LiveSession) {
        let r = session.lock();
        if !r.active() {
            return;
        }
        let Some(ms) = r.record["brief"]["budget"]["maxWallClockMs"].as_u64() else {
            return;
        };
        let supervisor = self.supervisor(r.id());
        let core = Arc::downgrade(&self.owner());
        let weak = Arc::downgrade(session);
        let s = supervisor.clone();
        *supervisor.timer.lock()=Some(tokio::spawn(async move{
            tokio::time::sleep(Duration::from_millis(ms)).await;
            s.timer.lock().take();
            if let (Some(core),Some(session))=(core.upgrade(),weak.upgrade()){
                s.cutoff.store(true,Ordering::Release);
                let frozen=session.lock().handle.as_ref().map(|h|h.snapshot());
                let _guard=s.tail.lock().await;
                if s.finalizing.load(Ordering::Acquire){return}
                core.capture_scout(&session,&s,frozen).await;
                if s.accepted.load(Ordering::Acquire){return}
                let (id,handle,scout)={
                    let mut r=session.lock();
                    if !r.active()||r.record["scout"].get("terminalState").is_some(){return}
                    r.record["scout"]["terminalState"]="budget_exhausted".into();
                    r.record["executionState"]="cancelled".into();
                    r.record["attentionState"]="stopped".into();
                    update(&mut r);
                    (r.id().to_owned(),r.handle.clone(),r.record["scout"].clone())
                };
                let result=core.registry().persist(&session).await;
                if let Some(h)=handle{let _=h.kill(Some(nix::sys::signal::Signal::SIGTERM));}
                if result.is_ok(){
                    let data=json!({"dimension":"time","observed":ms,"reportState":scout["reportState"]});
                    let mut event=data.clone();
                    event["reportPath"]=scout["reportPath"].clone();
                    let _=core.registry().event(&id,"scout.budget.exhausted",event).await;
                    let _=core.registry().transcript(&id,"lifecycle","broker","Scout budget exhausted",data).await;
                }
                core.registry().update(&id);
            }
        }).abort_handle());
    }
    pub(super) async fn fail_scout(&self, session: &LiveSession, message: &str) -> Result<()> {
        self.mark_failure(session, "initialize", message).await?;
        let handle = session.lock().handle.clone();
        if let Some(h) = handle {
            h.kill(Some(nix::sys::signal::Signal::SIGTERM))?
        }
        Ok(())
    }
    async fn mark_failure(&self, session: &LiveSession, phase: &str, message: &str) -> Result<()> {
        let at = now();
        let (id, path) = {
            let mut r = session.lock();
            let result = format!("Scout failed during {phase}: {message}");
            r.record["scout"]["terminalState"] = "failed".into();
            r.record["scout"]["launchFailure"] =
                json!({"phase":phase,"failedAt":at,"message":message});
            if phase != "execute" {
                r.record["scout"]["canary"] =
                    json!({"status":"failed","failedAt":at,"reason":message})
            }
            r.record["executionState"] = "failed".into();
            r.record["attentionState"] = "failed".into();
            r.record["latestPreview"] = jsjson::utf16_slice(&result, 0, Some(600)).into();
            r.record["latestPreviewKind"] = "none".into();
            r.latest_result = Some(result);
            update(&mut r);
            (r.id().to_owned(), r.record["scout"]["reportPath"].clone())
        };
        self.cancel_scout(&id);
        let kind = if phase == "initialize" {
            "scout.launch.failed"
        } else {
            "scout.run.failed"
        };
        let data = json!({"phase":phase,"message":message});
        if phase == "verify" {
            let _ = self
                .registry()
                .event(&id, "scout.canary.failed", data.clone())
                .await;
        }
        let _ = self
            .registry()
            .event(
                &id,
                kind,
                json!({"phase":phase,"message":message,"reportPath":path}),
            )
            .await;
        if phase == "initialize" {
            let _ = self
                .registry()
                .event(&id, "scout.canary.failed", data.clone())
                .await;
        }
        let _ = self
            .registry()
            .transcript(&id, "lifecycle", "broker", "Scout failed", data)
            .await;
        let _ = self.registry().persist(session).await;
        self.registry().update(&id);
        Ok(())
    }
    pub(super) async fn scout_exit(
        &self,
        session: &LiveSession,
        exit: ProcessExit,
    ) -> Result<bool> {
        let (id, cwd, scout, epoch) = {
            let r = session.lock();
            (
                r.id().to_owned(),
                text(&r.record["cwd"]).to_owned(),
                r.record["scout"].clone(),
                r.epoch,
            )
        };
        let s = self.supervisor(&id);
        if s.finalizing.swap(true, Ordering::AcqRel) {
            return Ok(false);
        }
        let _guard = s.tail.lock().await;
        self.capture_scout(session, &s, None).await;
        let error = s.trace_failure.lock().clone();
        let verdict = if let Some(error) = error {
            Some(format!(
                "Durable Scout trace could not be persisted: {error}"
            ))
        } else if let Some(baseline) = scout["workspaceStateHash"].as_str() {
            match self.workspaces.read(&cwd).await {
                Ok(hash) if hash == baseline => None,
                Ok(_) => Some(
                    "Scout changed observable repository state despite its read-only profile"
                        .into(),
                ),
                Err(e) => Some(format!("Post-run workspace verification failed: {e}")),
            }
        } else {
            Some("Scout has no pre-launch workspace state baseline".into())
        };
        if let Some(reason) = verdict {
            self.mark_failure(session, "verify", &reason).await?;
            return Ok(true);
        }
        if session.lock().record["scout"]["terminalState"] == "failed" {
            return Ok(true);
        }
        let at = now();
        session.lock().record["scout"]["canary"] = json!({"status":"verified","verifiedAt":at});
        let _ = self
            .registry()
            .event(
                &id,
                "scout.canary.verified",
                json!({"verifiedAt":at,"workspaceStateHash":scout["workspaceStateHash"]}),
            )
            .await;
        if session.lock().stop_requested {
            session.lock().record["scout"]["terminalState"] = "failed".into();
            return Ok(true);
        }
        if session.lock().record["scout"]["terminalState"] == "budget_exhausted" {
            return Ok(true);
        }
        if exit.exit_code != 0 && !s.accepted.load(Ordering::Acquire) {
            self.mark_failure(
                session,
                "execute",
                &format!("Cursor Scout exited with code {}", exit.exit_code),
            )
            .await?;
            return Ok(true);
        }
        let root = self.root().to_path_buf();
        let key = id.clone();
        let card = blocking(move || card::collect(&root, &key))
            .await
            .unwrap_or_default();
        if card.state != "complete" {
            let detail = if card.reason.is_empty() {
                format!(
                    "result state is {}",
                    text(&session.lock().record["scout"]["reportState"])
                )
            } else {
                card.reason
            };
            self.mark_failure(
                session,
                "execute",
                &format!("Cursor Scout did not produce a valid decision card: {detail}"),
            )
            .await?;
            return Ok(true);
        }
        *s.card.lock() = Some(card.clone());
        {
            let mut r = session.lock();
            r.record["scout"]["terminalState"] = "complete".into();
            r.record["scout"]["reportState"] = "complete".into();
            r.latest_result = Some(card.body.clone());
            r.record["latestPreview"] = jsjson::utf16_slice(&card.finding, 0, Some(600)).into();
            r.record["latestPreviewKind"] = "assistant".into();
            r.record["attentionState"] = "done".into();
            *s.completed.lock() = Some((epoch, now()));
            update(&mut r);
        }
        self.registry()
            .record_completion(&id, epoch, 1, false, false)?;
        let _ = self
            .registry()
            .event(
                &id,
                "scout.report.captured",
                json!({"reportPath":scout["reportPath"],"evidencePath":scout["evidencePath"],
            "tracePath":scout["tracePath"],"verdict":card.verdict,"basis":card.basis}),
            )
            .await;
        // The TS supervisor waits for this best-effort put before publishing
        // the process exit. Waits can already read the verified live receipt.
        let _ = self.registry().persist(session).await;
        Ok(true)
    }
    pub(super) fn live_scout_result(&self, id: &str, turn: u64, limit: usize) -> Option<Value> {
        if turn != 1 {
            return None;
        }
        let session = self.registry().session(id).ok()?;
        let mut r = session.lock();
        if !r.headless()
            || r.handle.is_none()
            || r.completed_turns == 0
            || r.record["scout"]["terminalState"] != "complete"
            || r.record["scout"]["canary"]["status"] != "verified"
        {
            return None;
        }
        let supervisor = self.scouts.lock().get(id)?.clone();
        let (epoch, at) = supervisor.completed.lock().clone()?;
        if !r.is_current(epoch) {
            return None;
        }
        let truth = self.truth(&mut r);
        let card = supervisor.card.lock();
        let mut out = Feed::result_fields(&r.record, truth, &card.as_ref()?.body, limit);
        out["provenance"] = "terminal-replay".into();
        out["status"] = "completed".into();
        out["completedAt"] = at.into();
        Some(out)
    }
    pub fn scout_decision_card(&self, id: &str) -> Result<Option<Value>> {
        let row = self.get(id)?;
        if row["profile"] != "scout" {
            return Ok(None);
        }
        Ok(self
            .supervisor(id)
            .card
            .lock()
            .as_ref()
            .and_then(|c| c.decision.clone()))
    }
    pub(super) async fn recover_scout(&self, session: &LiveSession) -> Result<bool> {
        let root = self.root().to_path_buf();
        let mut row = session.lock().record.clone();
        let (changed, row, card) = blocking(move || {
            let changed = Sessions::recover_scout(&root, &mut row, &now());
            let card = card::collect(&root, text(&row["id"])).ok();
            Ok((changed, row, card))
        })
        .await?;
        {
            let mut r = session.lock();
            r.record = row;
            if let Some(card) = card {
                r.latest_result = Some(card.body.clone());
                *self.supervisor(r.id()).card.lock() = Some(card);
            }
            if r.record["scout"]["terminalState"] == "complete" {
                r.completed_turns = r.completed_turns.max(1)
            }
        }
        if changed {
            self.registry().persist(session).await?
        }
        Ok(true)
    }
}
