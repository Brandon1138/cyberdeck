use super::{
    binding::{self, ResolvedSource},
    source::{scan, stamp},
    *,
};
use crate::{
    jsjson,
    store::{jobs::Sources, lines::Version, transcript_lines::*},
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashSet, VecDeque},
    fs::File,
    os::unix::fs::FileExt,
    path::PathBuf,
};

/// Own one per live session. Reads borrow a stable execution snapshot for
/// the whole scan. A failed scan never publishes a partially advanced state.
pub struct ContainerNativeSource {
    base: PathBuf,
    clock: Sources,
    cache: Option<ContainerObservation>,
}

type Capture<'a> = dyn FnMut(&str, &str, Value) -> Result<()> + 'a;

impl ContainerNativeSource {
    pub fn new(base: impl Into<PathBuf>) -> Self {
        Self {
            base: base.into(),
            clock: Sources::default(),
            cache: None,
        }
    }
    pub fn state_root(&self, id: &str) -> Result<PathBuf> {
        binding::state_root(&self.base, id)
    }
    pub fn binding_path(&self, id: &str) -> Result<PathBuf> {
        binding::binding_path(&self.base, id)
    }
    pub fn drop_binding(&mut self, id: &str) -> Result<()> {
        binding::drop_binding(&self.base, id)?;
        self.cache = None;
        Ok(())
    }
    pub fn resolve(&self, session: &Value) -> Result<ResolvedSource> {
        binding::resolve(&self.base, session, None).map(|(s, _)| s)
    }
    pub fn read(&mut self, session: &Value, window: BudgetWindow) -> Result<Value> {
        self.refresh(session, None)?.snapshot(window)
    }
    /// Continuity is delivered once per complete line, before meta filtering.
    /// Keep a consistent sink across polls. Its durable key survives a rescan.
    pub fn refresh(
        &mut self,
        session: &Value,
        mut capture: Option<&mut Capture<'_>>,
    ) -> Result<&ContainerObservation> {
        let prior = self.cache.take();
        let known = prior
            .as_ref()
            .and_then(|p| p.version.map(|v| (&p.source, v)));
        let (source, file) = binding::resolve(&self.base, session, known)?;
        let version = stamp(&file)?;
        let mut projection = match prior {
            Some(p)
                if p.source == source
                    && (p.has_sink || capture.is_none())
                    && p.reusable(&file, version)? =>
            {
                p
            }
            _ => ContainerObservation::new(source, capture.is_some()),
        };
        if projection.version != Some(version) {
            scan(&file, projection.end, version.size, |offset, raw| {
                projection.prefix.update(raw);
                let line = String::from_utf8_lossy(&raw[..raw.len() - 1]);
                projection.end = offset + raw.len() as u64;
                projection.has_sink &= capture.is_some();
                if !wire::trim(&line).is_empty() {
                    projection.observe(&line, offset, &self.clock, &mut capture)?;
                }
                Ok(true)
            })?;
            let after = stamp(&file)?;
            check(
                after == version || after.size > version.size,
                "ACTIVITY_SOURCE_TRUNCATED",
            )?;
            projection.version = Some(version);
        }
        Ok(self.cache.insert(projection))
    }
}

// A growing inode can also have arbitrary edits before the old EOF.
// Verify exactly the LF-committed bytes before parsing or capturing the tail.
fn prefix_matches(file: &File, end: u64, prefix: &Sha256) -> Result<bool> {
    let mut hash = Sha256::new();
    let mut chunk = vec![0; super::source::CHUNK];
    let mut at = 0;
    while at < end {
        let n = (end - at).min(chunk.len() as u64) as usize;
        file.read_exact_at(&mut chunk[..n], at)?;
        hash.update(&chunk[..n]);
        at += n as u64;
    }
    Ok(hash.finalize() == prefix.clone().finalize())
}

pub struct ContainerObservation {
    pub source: ResolvedSource,
    version: Option<Version>,
    has_sink: bool,
    prefix: Sha256,
    start: u64,
    end: u64,
    started_at: Option<String>,
    pending_id: Option<String>,
    stops: ClaudeTurnStops,
    ended: HashSet<String>,
    turns: Vec<Value>,
    bodies: Option<rusqlite::Connection>,
    body_bytes: usize,
    messages: VecDeque<Value>,
    model: Option<Value>,
    weekly: Value,
    session: Value,
    pub(super) boundaries: Vec<Value>,
    pub(super) activity: &'static str,
    pub(super) evidence: Option<Value>,
}

impl ContainerObservation {
    fn new(source: ResolvedSource, has_sink: bool) -> Self {
        Self {
            source,
            has_sink,
            version: None,
            prefix: Sha256::new(),
            start: 0,
            end: 0,
            started_at: None,
            pending_id: None,
            stops: ClaudeTurnStops::default(),
            ended: HashSet::new(),
            turns: vec![],
            bodies: None,
            body_bytes: 0,
            messages: VecDeque::new(),
            model: None,
            weekly: json!({}),
            session: json!({}),
            boundaries: vec![],
            activity: "unknown",
            evidence: None,
        }
    }

    fn reusable(&self, file: &File, v: Version) -> Result<bool> {
        let Some(old) = self.version else {
            return Ok(false);
        };
        Ok(old == v
            || (old.dev == v.dev
                && old.ino == v.ino
                && v.size > old.size
                && prefix_matches(file, self.end, &self.prefix)?))
    }

    fn interval(&self) -> Value {
        let s = &self.source;
        let mut v = json!({"sourceRoot":s.root,"path":s.path,"fromOffset":self.start,"throughOffset":self.end,
            "generation":s.generation,"executionId":s.execution_id});
        if let Some(at) = &self.started_at {
            v["startedAt"] = at.clone().into();
        }
        v
    }

    pub fn pending(&self) -> Option<Value> {
        if self.end <= self.start {
            return None;
        }
        let mut v = self.interval();
        if let Some(id) = self.pending_id.as_ref().filter(|s| !s.is_empty()) {
            v["providerTurnId"] = id.clone().into();
        }
        Some(v)
    }

    pub fn activity_version(&self) -> String {
        let s = &self.source;
        let id = self
            .evidence
            .as_ref()
            .and_then(|e| e["id"].as_str())
            .unwrap_or("unknown");
        format!(
            "{}:{}:{}:{}:{id}",
            s.execution_id, s.generation, s.native_session_id, self.end
        )
    }
    pub fn messages(&self) -> &VecDeque<Value> {
        &self.messages
    }
    pub fn model(&self) -> Option<&Value> {
        self.model.as_ref()
    }
    pub fn budget(&self, window: BudgetWindow) -> &Value {
        match window {
            BudgetWindow::Weekly => &self.weekly,
            BudgetWindow::Session => &self.session,
        }
    }

    pub fn snapshot(&self, window: BudgetWindow) -> Result<Value> {
        let mut out = json!({"turns":[],"messages":self.messages,"budget":self.budget(window),"boundaries":self.boundaries});
        out["turns"] = Value::Array(self.selected_turns(0, &HashSet::new())?);
        if let Some(model) = &self.model {
            out["model"] = model.clone();
        }
        if let Some(pending) = self.pending() {
            out["pending"] = pending;
        }
        merge(
            &mut out,
            &json!({"nativeSourceAvailable":true,"nativeSessionId":self.source.native_session_id,
            "nativeActivity":self.activity,"path":self.source.path,"activityVersion":self.activity_version()}),
        );
        if let Some(e) = &self.evidence {
            out["nativeActivityEvidence"] = e.clone();
        }
        Ok(out)
    }

    // Only explicit all-history snapshots materialize every answer. A normal
    // poll seeks directly past the exact last durable boundary.
    pub(super) fn selected_turns(&self, after: u64, seen: &HashSet<&str>) -> Result<Vec<Value>> {
        let start = self
            .turns
            .partition_point(|t| index(&t["data"]["nativeActivity"]["throughOffset"]) <= after);
        let mut result = Vec::new();
        for (i, t) in self.turns.iter().enumerate().skip(start) {
            if seen.contains(text(&t["providerTurnId"])) {
                continue;
            }
            let mut turn = t.clone();
            if turn["text"].is_null() {
                let db = self
                    .bodies
                    .as_ref()
                    .ok_or(StoreError::Invalid("NATIVE_SOURCE_ERROR"))?;
                turn["text"] = Value::String(db.query_row(
                    "SELECT body FROM bodies WHERE id=?",
                    [i],
                    |row| row.get(0),
                )?);
            }
            result.push(turn);
        }
        Ok(result)
    }

    fn push(&mut self, mut turn: Value) -> Result<()> {
        let body = text(&turn["text"]);
        if self.body_bytes + body.len() > 512 * 1024 {
            if self.bodies.is_none() {
                let db = rusqlite::Connection::open("")?;
                db.execute_batch(
                    "PRAGMA cache_size=-512; PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
                    CREATE TABLE bodies(id INTEGER PRIMARY KEY, body TEXT); BEGIN;",
                )?;
                self.bodies = Some(db);
            }
            if let Some(db) = &self.bodies {
                db.execute(
                    "INSERT INTO bodies VALUES (?,?)",
                    rusqlite::params![self.turns.len(), body],
                )?;
                turn["text"] = Value::Null;
            }
        } else {
            self.body_bytes += body.len();
        }
        self.turns.push(turn);
        Ok(())
    }

    fn observe(
        &mut self,
        line: &str,
        offset: u64,
        clock: &Sources,
        capture: &mut Option<&mut Capture<'_>>,
    ) -> Result<()> {
        let f = jsjson::document(line)?;
        if f["isSidechain"] == true {
            return Ok(());
        }
        let s = &self.source;
        let codex = s.provider == "codex";
        let p = &f["payload"];
        let conflict = if codex {
            f["type"] == "session_meta"
                && (p["id"] != s.native_session_id
                    || p["cwd"] != "/workspace"
                    || p["originator"] != "codex-tui")
        } else {
            f["sessionId"].is_string() && f["sessionId"] != s.native_session_id
        };
        check(!conflict, "NATIVE_BINDING_CONFLICT")?;
        if let Some(sink) = capture
            && let Some(message) = transcript_message(&s.provider, &f, true)
        {
            sink(
                &s.session_id,
                &format!("{}:{offset}", s.path.display()),
                message,
            )?;
        }
        if f["isMeta"] == true {
            return Ok(());
        }
        if let Some(model) = native_telemetry::model(&f, codex) {
            self.model = Some(model);
        }
        let now = if !f["timestamp"].is_string() || p["type"] == "turn_aborted" {
            clock.now()
        } else {
            String::new()
        };
        if codex {
            native_telemetry::observe(&f, &now, &mut self.weekly, &mut self.session);
        }
        if let Some(m) = transcript_message(&s.provider, &f, false) {
            if self.messages.len() == 20 {
                self.messages.pop_front();
            }
            self.messages.push_back(m);
        }
        check(
            codex || !is_claude_clear_frame(&f),
            "NATIVE_CONVERSATION_CLEARED",
        )?;
        let event = codex && f["type"] == "event_msg";
        if f["type"] == "turn_context" && self.started_at.is_none()
            || event && p["type"] == "task_started"
        {
            self.started_at = native_timestamp(&f["timestamp"]);
            self.pending_id = p["turn_id"].as_str().map(str::to_owned);
        }
        if !codex
            && f["type"] == "user"
            && f.get("toolUseResult").is_none()
            && self.started_at.is_none()
        {
            self.started_at = native_timestamp(&f["timestamp"]);
        }
        let completed = if !codex {
            self.stops.observe(line, &now)
        } else if event && p["type"] == "task_complete" {
            vec![parse_codex_turn(line, &now).ok_or(StoreError::Invalid("NATIVE_FINAL_INVALID"))?]
        } else if event && p["type"] == "turn_aborted" {
            parse_codex_abort(line, offset, &now).into_iter().collect()
        } else {
            vec![]
        };
        if let Some(a) = parse_native_activity(&s.provider, line, offset, &completed) {
            self.apply_activity(a);
        }
        for turn in completed {
            if !self.ended.insert(text(&turn["id"]).to_owned()) {
                continue;
            }
            self.boundaries
                .push(json!({"providerTurnId":turn["id"],"throughOffset":self.end}));
            let mut data = json!({});
            merge(&mut data, &turn["data"]);
            data["nativeSessionId"] = self.source.native_session_id.clone().into();
            data["nativeActivity"] = self.interval();
            self.push(json!({"providerTurnId":turn["id"],"providerOccurredAt":turn["occurredAt"],"text":turn["text"],
                "transport":"provider-native","data":data}))?;
            self.start = self.end;
            self.started_at = None;
            self.pending_id = None;
        }
        check(self.boundaries.len() <= 10000, "NATIVE_TURN_LIMIT")
    }

    fn apply_activity(&mut self, mut a: Value) {
        let e = &mut a["evidence"];
        if e["kind"] == "turn_aborted" && e["providerTurnId"].is_string() {
            self.boundaries.push(json!({"providerTurnId":e["providerTurnId"],"throughOffset":self.end,"nativeActivityId":e["id"]}));
        }
        let idle = a["state"] == "idle";
        let mut e = a["evidence"].take();
        if let Some(prev) = &self.evidence {
            if let (Some(at), Some(old)) = (e["occurredAt"].as_str(), prev["occurredAt"].as_str())
                && at < old
            {
                return;
            }
            if idle
                && self.activity == "working"
                && prev["providerTurnId"].is_string()
                && e["providerTurnId"].is_string()
                && prev["providerTurnId"] != e["providerTurnId"]
            {
                return;
            }
        }
        let s = &self.source;
        merge(
            &mut e,
            &json!({"generation":s.generation,"executionId":s.execution_id,"nativeSessionId":s.native_session_id,
            "receiptData":{"nativeSessionId":s.native_session_id,"nativeActivity":self.interval()}}),
        );
        self.activity = if idle { "idle" } else { "working" };
        self.evidence = Some(e);
    }
}
