//! Single-entry, registry-local memoization for small immutable responses.
//! A hit never joins the blocking pool or waits on an in-progress refresh.
use crate::{
    protocol::MethodResult,
    server::{Connection, Method, MethodRegistry},
};
use futures::future::BoxFuture;
use parking_lot::Mutex;
use serde_json::{Value, value::RawValue};
use std::sync::Arc;

// Bound both the number of allocations and the bytes cloned on the reactor.
// Don't walk an unbounded result just to decide not to cache it.
pub(super) fn small(value: &Value) -> bool {
    fn fits(v: &Value, nodes: &mut usize, bytes: &mut usize) -> bool {
        if *nodes == 0 {
            return false;
        }
        *nodes -= 1;
        match v {
            Value::String(s) => consume(bytes, s.len()),
            Value::Object(o) => o
                .iter()
                .all(|(k, v)| consume(bytes, k.len()) && fits(v, nodes, bytes)),
            Value::Array(a) => a.iter().all(|v| fits(v, nodes, bytes)),
            _ => true,
        }
    }
    fn consume(left: &mut usize, size: usize) -> bool {
        if size > *left {
            return false;
        }
        *left -= size;
        true
    }
    fits(value, &mut 64, &mut 8192)
}

type Generation = [u64; 2];
struct Entry {
    generation: Generation,
    params: Box<RawValue>,
    value: Value,
}

struct Cached<F> {
    generation: F,
    inner: Arc<dyn Method>,
    last: Mutex<Option<Entry>>,
}

impl<F: Fn() -> Option<Generation> + Send + Sync> Method for Cached<F> {
    fn call(&self, conn: Connection, params: Box<RawValue>) -> BoxFuture<'_, MethodResult> {
        // Match the exact previously validated fragment, including duplicate
        // fields and escapes. Errors and unbounded parameters are never cached.
        let Some(generation) = (self.generation)().filter(|_| params.get().len() <= 512) else {
            return self.inner.call(conn, params);
        };
        if let Some(last) = self.last.try_lock()
            && let Some(entry) = last.as_ref()
            && entry.generation == generation
            && entry.params.get() == params.get()
        {
            return Box::pin(std::future::ready(Ok(entry.value.clone())));
        }
        Box::pin(async move {
            let value = self.inner.call(conn, params.clone()).await?;
            // A write can race a cold read. Don't tag the older value with the
            // newer generation, or publish a miss over a concurrent refresh.
            if small(&value)
                && let Some(mut last) = self.last.try_lock()
                && (self.generation)() == Some(generation)
            {
                *last = Some(Entry {
                    generation,
                    params,
                    value: value.clone(),
                });
            }
            Ok(value)
        })
    }
}

pub(crate) fn cache_read(
    registry: &mut MethodRegistry,
    name: &'static str,
    generation: impl Fn() -> Option<Generation> + Send + Sync + 'static,
) {
    registry.wrap_read(name, |inner| {
        Box::new(Cached {
            generation,
            inner,
            last: Mutex::default(),
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        jsjson,
        paths::AppPaths,
        protocol::{JsonlDecoder, ServerFrame},
        store::SessionStore,
    };
    use serde_json::json;
    use std::{fs, path::Path};

    fn registry(root: &Path) -> MethodRegistry {
        MethodRegistry::for_state_mode(
            &AppPaths {
                app_state_directory: root.into(),
                broker_socket_path: root.join("unused"),
            },
            None,
            true,
        )
        .unwrap()
    }

    async fn call(registry: &MethodRegistry, method: &str, params: &Value) -> MethodResult {
        let (conn, _rx) = Connection::new();
        let body = json!({"type":"request","id":1,"method":method,"params":params});
        let request = JsonlDecoder::parse(jsjson::stringify(&body).unwrap().as_bytes()).unwrap();
        let ServerFrame::Response { outcome, .. } = registry.dispatch(&conn, request).await else {
            panic!("missing response");
        };
        outcome
    }

    fn seed(root: &Path, source: &str) -> Value {
        let fixture = jsjson::parse(source).unwrap();
        for row in fixture["before"].as_array().unwrap() {
            let path = root.join(row["path"].as_str().unwrap());
            if let Some(body) = row["body"].as_str() {
                fs::write(path, body).unwrap();
            } else {
                fs::create_dir_all(path).unwrap();
            }
        }
        fixture
    }

    #[tokio::test]
    async fn cached_launch_record_tracks_the_param_and_both_list_aliases_follow_deletion() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        seed(
            root,
            include_str!("../../tests/oracles/p2-fleet/unpin.json"),
        );
        let row = SessionStore::new(root).load().unwrap().remove(0);
        let id = &row["id"];
        let args = json!({"sessionId":id});
        let r = registry(root);
        let methods = [
            "session.list",
            "thread.list",
            "execution.health",
            "telemetry.health",
        ];
        for method in methods {
            let first = call(&r, method, &json!({})).await.unwrap();
            assert_eq!(call(&r, method, &json!({})).await.unwrap(), first);
        }
        let method = "session.launchRecord";
        for _ in 0..2 {
            assert_eq!(call(&r, method, &args).await.unwrap()["sessionId"], *id);
        }
        assert_eq!(
            call(&r, method, &json!({"sessionId":"bad"}))
                .await
                .unwrap_err()
                .code,
            "INVALID_REQUEST"
        );
        call(&r, "session.togglePin", &args).await.unwrap();
        call(&r, "session.delete", &args).await.unwrap();
        assert_eq!(
            call(&r, method, &args).await.unwrap_err().code,
            "SESSION_NOT_FOUND"
        );
        for name in ["thread.list", "session.list"] {
            assert_eq!(call(&r, name, &json!({})).await.unwrap(), json!([]));
        }
    }

    #[tokio::test]
    async fn cached_preference_reads_follow_broker_and_external_appends() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let r = registry(root);
        let read = "fleet.nvimLayout";
        let empty = json!({});
        let first = call(&r, read, &empty).await.unwrap();
        assert_eq!(call(&r, read, &empty).await.unwrap(), first);
        call(&r, "fleet.nvimLayout.set", &json!({"enabled":true}))
            .await
            .unwrap();
        assert_eq!(call(&r, read, &empty).await.unwrap(), json!(true));
        assert_eq!(call(&r, read, &empty).await.unwrap(), json!(true));
        // A row appended by anything else must also invalidate the reactor hit.
        let path = root.join("ui/fleet-preferences.jsonl");
        let mut body = fs::read_to_string(&path).unwrap();
        body.push_str(r#"{"recordType":"fleet.nvim-layout","eventId":"00000000-0000-4000-8000-000000000001","persistedAt":"2026-12-17T00:00:00.000Z","key":"/@nvim-layout","enabled":false}"#);
        body.push('\n');
        fs::write(&path, body).unwrap();
        assert_eq!(call(&r, read, &empty).await.unwrap(), json!(false));
        let list = "agent.instruction.list";
        let args = json!({"targetSessionId":"10000000-0000-4000-8000-000000000000"});
        assert_eq!(call(&r, list, &args).await.unwrap(), json!([]));
        assert_eq!(call(&r, list, &args).await.unwrap(), json!([]));
    }

    #[tokio::test]
    async fn workflow_lists_share_latest_rows_and_revalidate_participants() {
        let tmp = tempfile::tempdir().unwrap();
        let f = seed(
            tmp.path(),
            include_str!("../../tests/oracles/p2-jobs/workflows.json"),
        );
        let r = registry(tmp.path());
        let params = &f["calls"][0]["params"];
        let actor = json!({"actorSessionId":params["actorSessionId"]});
        let list = "agent.workflow.list";
        let all = "workflow.list";
        let empty = json!({});
        let first = call(&r, all, &empty).await.unwrap();
        assert_eq!(first.as_array().unwrap().len(), 1);
        assert_eq!(
            call(&r, list, &empty).await.unwrap_err().code,
            "INVALID_REQUEST"
        );
        let run = call(&r, "agent.workflow.create", params).await.unwrap();
        let id = &run["id"];
        let second = call(&r, list, &actor).await.unwrap();
        assert_eq!(second[1], run);
        assert_eq!(call(&r, all, &empty).await.unwrap(), second);
        let stranger = json!({"actorSessionId":"20000000-0000-4000-8000-000000000000"});
        assert_eq!(call(&r, list, &stranger).await.unwrap(), json!([]));
        for (cancel, input) in [
            (
                "agent.workflow.cancel",
                json!({"runId":id,"actorSessionId":params["actorSessionId"]}),
            ),
            ("workflow.cancel", json!({"runId":id,"reason":"operator"})),
        ] {
            let changed = call(&r, cancel, &input).await.unwrap();
            let rows = call(&r, all, &empty).await.unwrap();
            assert_eq!(rows[1], changed);
            assert_eq!(rows[0], first[0]);
            assert_eq!(call(&r, list, &actor).await.unwrap(), rows);
        }
    }

    #[tokio::test]
    async fn live_jobs_replace_cached_startup_replies_and_keep_delivery_state() {
        let tmp = tempfile::tempdir().unwrap();
        let f = seed(
            tmp.path(),
            include_str!("../../tests/oracles/p2-jobs/jobs.json"),
        );
        let r = registry(tmp.path());
        let empty = json!({});
        for name in [
            "job.list",
            "job.reportBacks",
            "control.queue",
            "control.budget",
            "control.reconciliation",
        ] {
            let first = call(&r, name, &empty).await.unwrap();
            assert_eq!(call(&r, name, &empty).await.unwrap(), first);
        }
        let report = &f["calls"][3]["params"];
        let ack = &f["calls"][5]["params"];
        call(&r, "job.report", report).await.unwrap();
        for state in ["pending", "delivered"] {
            if state == "delivered" {
                call(&r, "job.acknowledgeReport", ack).await.unwrap();
            }
            let job = call(&r, "job.get", ack).await.unwrap();
            let reports = call(&r, "job.reportBacks", &empty).await.unwrap();
            assert_eq!(reports[0]["state"], state);
            assert_eq!(job["reportBack"], reports[0]);
            let rows = call(&r, "job.list", &empty).await.unwrap();
            assert!(rows.as_array().unwrap().contains(&job));
        }
    }

    #[test]
    fn inline_budget_limits_empty_keys_strings_and_nested_values() {
        assert!(small(&json!({"enabled":false})));
        assert!(!small(&json!({"field":"x".repeat(8192)})));
        assert!(!small(&Value::Array(vec![Value::Null; 64])));
        let deep = format!("{}0{}", "[".repeat(4096), "]".repeat(4096));
        assert!(!small(&jsjson::document(&deep).unwrap()));
    }
}
