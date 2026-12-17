//! A receipt authorizes only first input. Publication and removal retain the
//! mutex inside the blocking task even when a forwarding future is dropped.
use super::super::blocking;
use super::{ProviderError, Result};
use crate::{
    jsjson,
    store::{files, jobs::Sources},
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Mutex;

pub fn bootstrap_path(home: &Path, actor: &str) -> Result<PathBuf> {
    if actor.is_empty()
        || !actor
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(ProviderError::new("Invalid bootstrap actor"));
    }
    Ok(home
        .join("cyberdeck-bootstrap")
        .join(format!("{actor}.json")))
}

pub async fn read_bootstrap(home: &Path, actor: &str) -> Option<Value> {
    let path = bootstrap_path(home, actor).ok()?;
    let text = tokio::fs::read_to_string(path).await.ok()?;
    let v = jsjson::document(&text).ok()?;
    let timestamp = v["createdAt"].as_str()?;
    if v.as_object()?.len() != 4
        || v["actorSessionId"] != actor
        || v["nativeSessionId"].as_str()?.is_empty()
        || v["cwd"].as_str()?.is_empty()
        || !iso(timestamp)
    {
        return None;
    }
    Some(v.into_value())
}
fn iso(s: &str) -> bool {
    let Some(s) = s.strip_suffix('Z') else {
        return false;
    };
    let (main, fraction) = s.split_once('.').map_or((s, None), |(a, b)| (a, Some(b)));
    if main.len() == 16 && fraction.is_none() {
        return iso(&format!("{main}:00Z"));
    }
    main.len() == 19
        && main.as_bytes()[10] == b'T'
        && main.as_bytes()[17] < b'6'
        && fraction.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
        && time::OffsetDateTime::parse(
            &format!("{main}Z"),
            &time::format_description::well_known::Rfc3339,
        )
        .is_ok()
}

#[derive(Default)]
struct State {
    request: Option<(Value, String)>,
    native_id: Option<String>,
    revoked: bool,
}
pub struct CodexRemoteBootstrap {
    home: PathBuf,
    actor: String,
    clock: Sources,
    state: Arc<Mutex<State>>,
}
fn starts(method: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|s| method.starts_with(s))
}
impl CodexRemoteBootstrap {
    pub fn new(home: PathBuf, actor: String) -> Self {
        Self::with_clock(home, actor, Sources::default())
    }
    pub fn with_clock(home: PathBuf, actor: String, clock: Sources) -> Self {
        Self {
            home,
            actor,
            clock,
            state: Arc::default(),
        }
    }
    pub async fn outgoing(&self, data: &str) -> Result<()> {
        self.outgoing_frame(&jsjson::document(data)?.0).await
    }
    pub(super) async fn outgoing_frame(&self, frame: &Value) -> Result<()> {
        if frame.is_null() {
            return Err(ProviderError::new(
                "Cannot read properties of null (reading 'method')",
            ));
        }
        let method = frame["method"].as_str().unwrap_or_default();
        if method == "thread/start" {
            let mut state = self.state.lock().await;
            if state.request.is_none()
                && frame["params"]["ephemeral"] != true
                && (frame["id"].is_number() || frame["id"].is_string())
                && let Some(cwd) = frame["params"]["cwd"].as_str()
            {
                state.request = Some((frame["id"].clone(), cwd.to_owned()));
                return Ok(());
            }
            drop(state);
            self.revoke().await?;
        } else if method.starts_with("turn/")
            || method == "review/start"
            || method.strip_prefix("thread/").is_some_and(|s| {
                starts(
                    s,
                    &[
                        "resume",
                        "fork",
                        "rollback",
                        "compact",
                        "archive",
                        "queue/",
                        "realtime/",
                        "inject_items",
                        "sample",
                        "shellCommand",
                        "revert",
                        "prepareApprovedPlan",
                    ],
                )
            })
        {
            self.revoke().await?;
        }
        Ok(())
    }
    pub async fn incoming(&self, data: &str) -> Result<()> {
        let frame = jsjson::document(data)?;
        if frame.is_null() {
            return Err(ProviderError::new(
                "Cannot read properties of null (reading 'method')",
            ));
        }
        let method = frame["method"].as_str().unwrap_or_default();
        let activity = method == "error"
            || starts(method, &["turn/", "item/"])
            || method.strip_prefix("thread/").is_some_and(|s| {
                starts(
                    s,
                    &[
                        "queue/",
                        "realtime/",
                        "compacted",
                        "reverted",
                        "archived",
                        "deleted",
                        "closed",
                    ],
                )
            })
            || method == "thread/status/changed" && frame["params"]["status"]["type"] == "active";
        if !activity && (frame.get("method").is_some() || frame.get("id").is_none()) {
            return Ok(());
        }
        let mut state = self.state.clone().lock_owned().await;
        if activity {
            if state.native_id.as_deref().is_none_or(str::is_empty)
                || frame["params"].get("threadId").is_none()
                || frame["params"]["threadId"].as_str() == state.native_id.as_deref()
            {
                drop(state);
                return self.revoke().await;
            }
            return Ok(());
        }
        let Some((id, cwd)) = &state.request else {
            return Ok(());
        };
        if state.revoked || frame["id"] != *id {
            return Ok(());
        }
        let thread = &frame["result"]["thread"];
        if frame.get("error").is_some()
            || !thread["id"].is_string()
            || thread["cwd"] != cwd.as_str()
            || !thread["turns"].as_array().is_some_and(Vec::is_empty)
        {
            drop(state);
            return self.revoke().await;
        }
        state.native_id = thread["id"].as_str().map(String::from);
        let receipt = json!({"actorSessionId":self.actor,"nativeSessionId":thread["id"],"cwd":thread["cwd"],"createdAt":self.clock.now()});
        let path = bootstrap_path(&self.home, &self.actor)?;
        let body = jsjson::stringify(&receipt)? + "\n";
        blocking(move || {
            let _guard = state;
            files::write_atomic_private_file(&path, body)?;
            Ok(())
        })
        .await
    }
    pub async fn revoke(&self) -> Result<()> {
        let mut state = self.state.clone().lock_owned().await;
        state.revoked = true;
        let path = bootstrap_path(&self.home, &self.actor)?;
        blocking(move || {
            let _guard = state;
            files::optional(std::fs::remove_file(path))?;
            Ok(())
        })
        .await
    }
}
