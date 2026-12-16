use super::*;
use std::collections::HashSet;
use tokio::{sync::Notify, time::Instant};

impl SessionCore {
    /// One wake permit per caller. No replay cloning or file reads on the bus.
    pub async fn wait_for_worker_results(
        &self,
        targets: &[(String, u64)],
        timeout: Duration,
        max_result_chars: usize,
    ) -> Result<Value> {
        let deadline = Instant::now() + timeout.min(Duration::from_secs(600));
        let feed = self
            .feed()
            .cloned()
            .ok_or_else(|| internal("Feed unavailable"))?;
        // Several targets can name the same worker. A frame only dirties
        // that worker, regardless of the total width of this wait.
        let mut requested = HashMap::<String, u64>::new();
        for (id, turn) in targets {
            let goal = requested.entry(id.clone()).or_default();
            *goal = (*goal).max(*turn);
        }
        let requested = Arc::new(requested);
        let ids = requested.clone();
        let dirty = Arc::new(Mutex::new(ids.keys().cloned().collect::<HashSet<_>>()));
        let pending = dirty.clone();
        let wake = Arc::new(Notify::new());
        let signal = wake.clone();
        let _subscription = self.registry().bus.subscribe(move |event| {
            if let SessionUpdate::Session(id) = event
                && ids.contains_key(id)
                && pending.lock().insert(id.clone())
            {
                signal.notify_one()
            }
        });
        let mut waiting = HashSet::new();
        loop {
            let changed = std::mem::take(&mut *dirty.lock());
            for id in changed {
                let truth = self.worker_truth(&id)?;
                let done = truth["completedTurns"].as_u64().unwrap_or_default();
                if done < requested[&id]
                    && !matches!(
                        text(&truth["state"]),
                        "failed"
                            | "errored"
                            | "provider-limit"
                            | "stopped"
                            | "interrupted"
                            | "exited"
                            | "blocked-modal"
                            | "blocked-composer"
                            | "stalled"
                    )
                {
                    waiting.insert(id);
                } else {
                    waiting.remove(&id);
                }
            }
            if waiting.is_empty() || Instant::now() >= deadline {
                let snapshot = feed.clone();
                let requested = targets.to_vec();
                let max_result_chars = max_result_chars.clamp(200, 4000);
                let mut results = blocking(move || {
                    snapshot
                        .worker_results(&requested, max_result_chars)
                        .map_err(|e| {
                            if e.code == "SESSION_NOT_FOUND" {
                                Error::new("SESSION_NOT_FOUND", e.message)
                            } else {
                                internal(e.message)
                            }
                        })
                })
                .await?;
                let waiting = results
                    .iter()
                    .any(|r| matches!(text(&r["status"]), "working" | "waiting"));
                if !waiting || Instant::now() >= deadline {
                    for (result, (_, turn)) in results.iter_mut().zip(targets) {
                        feed.deliver(result, *turn, "fresh");
                    }
                    return Ok(json!({"timedOut":waiting,"results":results}));
                }
            }
            let _ = tokio::time::timeout_at(deadline, wake.notified()).await;
        }
    }
}
