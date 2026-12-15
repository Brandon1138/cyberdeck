//! Per-process counters. Recovery never invents admission for a prior process.
use super::{jobs::Sources, list};
use crate::jsjson;
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Default)]
struct Scope {
    started: i64,
    admitted: HashSet<String>,
    settled: HashSet<String>,
    tokens: Option<f64>,
    bytes: f64,
    unknown: usize,
}

pub struct BudgetLedger {
    declaration: Value,
    scopes: IndexMap<String, Scope>,
    sources: Sources,
}
impl BudgetLedger {
    pub fn new(declaration: Value, sources: Sources) -> Self {
        Self {
            declaration,
            scopes: IndexMap::new(),
            sources,
        }
    }
    fn blocked(&self, scope: &Scope) -> Option<&'static str> {
        let max = |key: &str| self.declaration[key].as_f64();
        if max("maxJobs").is_some_and(|n| scope.admitted.len() as f64 >= n) {
            return Some("MAX_JOBS");
        }
        if max("maxWallClockMs").is_some_and(|n| (self.sources.ms() - scope.started) as f64 >= n) {
            return Some("MAX_WALL_CLOCK_MS");
        }
        if let Some(limit) = max("maxTotalTokens") {
            if scope.tokens.unwrap_or_default() >= limit {
                return Some("MAX_TOTAL_TOKENS");
            }
            if scope.unknown > 0 {
                return Some("UNPROVABLE_TOKEN_USAGE");
            }
        }
        max("maxArtifactBytes")
            .filter(|n| scope.bytes >= *n)
            .map(|_| "MAX_ARTIFACT_BYTES")
    }
    pub fn admit(&mut self, root: &str, job: &str) -> Result<(), &'static str> {
        if let Some(scope) = self.scopes.get(root) {
            if scope.admitted.contains(job) {
                return Ok(());
            }
            if let Some(reason) = self.blocked(scope) {
                return Err(reason);
            }
        }
        self.scopes
            .entry(root.into())
            .or_insert_with(|| Scope {
                started: self.sources.ms(),
                ..Scope::default()
            })
            .admitted
            .insert(job.into());
        Ok(())
    }
    pub fn settle(&mut self, root: &str, job: &str, result: &Value, usage: &Value) {
        let Some(scope) = self.scopes.get_mut(root) else {
            return;
        };
        if !scope.settled.insert(job.into()) {
            return;
        }
        let tokens = usage["totalTokens"].as_f64().or_else(|| {
            let input = usage["inputTokens"].as_f64();
            let output = usage["outputTokens"].as_f64();
            (input.is_some() || output.is_some())
                .then(|| input.unwrap_or_default() + output.unwrap_or_default())
        });
        if let Some(n) = tokens {
            *scope.tokens.get_or_insert(0.0) += n
        } else {
            scope.unknown += 1
        }
        scope.bytes += list(result, "artifacts")
            .iter()
            .filter_map(|a| a["byteLength"].as_f64())
            .sum::<f64>();
    }
    pub fn report(&self) -> Value {
        let mut scopes = Vec::with_capacity(self.scopes.len());
        for (id, scope) in &self.scopes {
            let reason = self.blocked(scope);
            let mut usage = json!({
                "schemaVersion":1,
                "jobsStarted":scope.admitted.len(),
                "jobsSettled":scope.settled.len(),
                "wallClockMs":(self.sources.ms()-scope.started).max(0)
            });
            if let Some(tokens) = scope.tokens {
                usage["totalTokens"] = jsjson::number(tokens)
            }
            usage["artifactBytes"] = jsjson::number(scope.bytes);
            usage["jobsWithUnknownUsage"] = scope.unknown.into();
            usage["updatedAt"] = self.sources.now().into();
            let mut row = json!({"scopeId":id,"usage":usage,"exhausted":reason.is_some()});
            if let Some(reason) = reason {
                row["reason"] = reason.into()
            }
            scopes.push(row);
        }
        json!({"declaration":self.declaration,"scopes":scopes})
    }
}

pub struct AdmissionScheduler {
    limits: Value,
    open: bool,
    queue: IndexMap<String, Value>,
    reservations: IndexMap<String, Value>,
    sources: Sources,
}
impl AdmissionScheduler {
    pub fn new(limits: Value, sources: Sources) -> Self {
        Self {
            limits,
            open: false,
            queue: IndexMap::new(),
            reservations: IndexMap::new(),
            sources,
        }
    }
    pub fn set_open(&mut self, open: bool) {
        self.open = open
    }
    pub fn enqueue(&mut self, candidate: Value) {
        if let Some(id) = candidate["jobId"].as_str()
            && !self.reservations.contains_key(id)
        {
            self.queue.entry(id.into()).or_insert(candidate);
        }
    }
    // Stable sort preserves Map insertion order for same-millisecond arrivals.
    fn ordered(&self) -> Vec<&Value> {
        let mut rows: Vec<_> = self.queue.values().collect();
        rows.sort_by(|a, b| {
            jsjson::locale_compare(
                a["enqueuedAt"].as_str().unwrap_or_default(),
                b["enqueuedAt"].as_str().unwrap_or_default(),
            )
        });
        rows
    }
    fn blocked(&self, c: &Value) -> Option<&'static str> {
        if c["provider"] == "claude" && c.get("model").is_none() {
            return Some("CLAUDE_LAUNCH_REQUIRES_EXPLICIT_MODEL");
        }
        if self.limits["maxConcurrentJobs"]
            .as_u64()
            .is_some_and(|n| self.reservations.len() as u64 >= n)
        {
            return Some("MAX_CONCURRENT_JOBS");
        }
        let full = |key: &str, limit: &Value| {
            limit.as_u64().is_some_and(|n| {
                self.reservations
                    .values()
                    .filter(|r| r[key] == c[key])
                    .count() as u64
                    >= n
            })
        };
        if full(
            "provider",
            &self.limits["maxConcurrentPerProvider"][c["provider"].as_str().unwrap_or_default()],
        ) {
            return Some("MAX_CONCURRENT_PER_PROVIDER");
        }
        full("repositoryKey", &self.limits["maxConcurrentPerRepository"])
            .then_some("MAX_CONCURRENT_PER_REPOSITORY")
    }
    pub fn admit_next(&mut self) -> Option<Value> {
        if !self.open {
            return None;
        }
        let c = self
            .ordered()
            .into_iter()
            .find(|c| self.blocked(c).is_none())?;
        let id = c["jobId"].as_str()?.to_owned();
        let reservation = json!({"reservationId":self.sources.id(),"jobId":id,"provider":c["provider"],"repositoryKey":c["repositoryKey"],"reservedAt":self.sources.now()});
        self.queue.shift_remove(&id);
        self.reservations.insert(id, reservation.clone());
        Some(reservation)
    }
    pub fn release(&mut self, id: &str) -> bool {
        self.reservations.shift_remove(id).is_some()
    }
    pub fn withdraw(&mut self, id: &str) -> bool {
        self.queue.shift_remove(id).is_some()
    }
    pub fn snapshot(&self) -> Value {
        let queued:Vec<_>=self.ordered().into_iter().map(|c| {
            let block=self.blocked(c).unwrap_or("MAX_CONCURRENT_JOBS");
            json!({
                "jobId":c["jobId"], "provider":c["provider"], "repositoryKey":c["repositoryKey"],
                "enqueuedAt":c["enqueuedAt"], "blockedBy":block
            })
        }).collect();
        json!({"limits":self.limits,"admissionOpen":self.open,"reservations":self.reservations.values().collect::<Vec<_>>(),"queued":queued})
    }
}
