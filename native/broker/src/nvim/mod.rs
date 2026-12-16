//! The Lua module owns presentation. This side owns identity, guard state and Git evidence.
mod binding;
mod changes;
mod hooks;
mod layout;
mod pane;
pub use binding::*;
pub use changes::*;
pub use hooks::*;
pub use layout::*;
pub use pane::*;

use crate::{
    jsjson,
    tmux::{Error, Executor, Mode, Result, pane_index, resolve},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::path::Path;

pub const NVIM_PROTOCOL_VERSION: u32 = 1;
pub const NVIM_SOCKET_DIRECTORY_PREFIX: &str = "/tmp/cyberdeck-nvim-";
pub fn nvim_socket_directory(uid: u32) -> String {
    format!("{NVIM_SOCKET_DIRECTORY_PREFIX}{uid}")
}
pub fn nvim_server_address(pane_id: &str, uid: u32) -> Result<String> {
    let index = pane_index(pane_id)
        .ok_or_else(|| Error::new("INVALID_PANE_ID", format!("Not a tmux pane id: {pane_id}")))?;
    Ok(format!("{}/pane-{index}.sock", nvim_socket_directory(uid)))
}

pub fn quickfix_entries(worktree: &str, changes: &WorktreeChangeSet) -> Result<Vec<Value>> {
    changes
        .changes
        .iter()
        .map(|change| {
            let path = resolve(&Path::new(worktree).join(&change.path))?;
            Ok(json!({"filename":path,"lnum":change.line,"col":1,"text":change.text}))
        })
        .collect()
}
pub fn worktree_request(
    session: &str,
    worktree: &str,
    subject: &str,
    live: bool,
    changes: &WorktreeChangeSet,
) -> Result<Value> {
    let suffix = if changes.dropped == 0 {
        String::new()
    } else {
        format!(" (+{} more)", changes.dropped)
    };
    let title = format!(
        "Cyberdeck · {subject} · {}{suffix}",
        changes.baseline["label"].as_str().unwrap_or_default()
    );
    Ok(
        json!({"session":session,"worktree":worktree,"title":title,"live":live,
        "baseline":changes.baseline,"entries":quickfix_entries(worktree,changes)?}),
    )
}

pub fn encode_nvim_payload(request: &Value) -> Result<String> {
    let mut wire = jsjson::Document(jsjson::clone_value(request));
    wire["protocolVersion"] = NVIM_PROTOCOL_VERSION.into();
    Ok(STANDARD.encode(jsjson::stringify(&wire).map_err(std::io::Error::other)?))
}
pub fn decode_nvim_payload(encoded: &str) -> Result<Value> {
    let bytes = STANDARD.decode(encoded).map_err(std::io::Error::other)?;
    jsjson::parse_slice(&bytes).map_err(|e| Error::new("", e.to_string()))
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryPoint {
    Open,
    Refresh,
}

pub fn remote_expr_args(address: &str, entry: EntryPoint, request: &Value) -> Result<Vec<String>> {
    let method = match entry {
        EntryPoint::Open => "open",
        EntryPoint::Refresh => "refresh",
    };
    let version = NVIM_PROTOCOL_VERSION;
    let payload = encode_nvim_payload(request)?;
    let setup = "load contrib/nvim from this Cyberdeck installation and restart nvim in this pane";
    let lua = format!(
        "(function() \
local ok, module = pcall(require, 'cyberdeck') \
if not ok then return 'error: Cyberdeck nvim module is missing or failed to load; {setup}: ' .. tostring(module) end \
if type(module) ~= 'table' or module.protocol_version == nil then return 'error: Cyberdeck nvim module has no protocol_version export (older module); {setup}' end \
if module.protocol_version ~= {version} then return 'error: Cyberdeck nvim protocol mismatch (client {version}, module ' .. tostring(module.protocol_version) .. '); {setup}' end \
if type(module.{method}) ~= 'function' then return 'error: Cyberdeck nvim module has no {method} export; {setup}' end \
return module.{method}('{payload}') end)()"
    );
    let quoted = jsjson::stringify(&Value::String(lua)).map_err(std::io::Error::other)?;
    Ok(vec![
        "--server".into(),
        address.into(),
        "--remote-expr".into(),
        format!("luaeval({quoted})"),
    ])
}

pub async fn call_nvim(
    exec: &dyn Executor,
    path: &str,
    address: &str,
    entry: EntryPoint,
    request: &Value,
) -> Result<String> {
    let args = remote_expr_args(address, entry, request)?;
    let result = exec
        .run(
            path,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
            Mode::Capture,
        )
        .await;
    if !result.success() {
        return Err(Error::new(
            "NVIM_NOT_SERVING",
            format!(
                "nvim did not answer on {address}. Add `require(\"cyberdeck\").listen()` to your nvim config and restart nvim in this pane."
            ),
        ));
    }
    let answer = result.stdout.trim_matches(crate::tmux::js_space);
    if let Some(message) = answer.strip_prefix("error:") {
        return Err(Error::new(
            "NVIM_REQUEST_REJECTED",
            format!(
                "nvim rejected the request: {}",
                message.trim_matches(crate::tmux::js_space)
            ),
        ));
    }
    Ok(answer.into())
}
pub fn is_worker_live(record: &Value) -> bool {
    matches!(
        record["executionState"].as_str(),
        Some("active" | "starting")
    )
}
pub fn worktree_subject(record: &Value) -> String {
    record["name"]
        .as_str()
        .map(|s| s.trim_matches(crate::tmux::js_space))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            record["id"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(8)
                .collect()
        })
}
pub fn select_session<'a>(records: &'a [Value], query: &str) -> Result<&'a Value> {
    let wanted = query.trim_matches(crate::tmux::js_space);
    if let Some(record) = records.iter().find(|r| r["id"] == wanted) {
        return Ok(record);
    }
    let matches = records
        .iter()
        .filter(|r| r["name"] == wanted)
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [only] => Ok(only),
        [] => Err(Error::new(
            "SESSION_NOT_FOUND",
            format!("No session matches {wanted}"),
        )),
        many => {
            let ids = many
                .iter()
                .filter_map(|r| r["id"].as_str())
                .collect::<Vec<_>>()
                .join(", ");
            Err(Error::new(
                "SESSION_AMBIGUOUS",
                format!("Several sessions are named {wanted}; name one by id: {ids}"),
            ))
        }
    }
}

pub fn checkout_identity(checkout: &str) -> String {
    format!("checkout:{checkout}")
}
pub fn is_checkout_occupied(checkout: &str, records: &[Value]) -> bool {
    fn trim(path: &str) -> &str {
        let p = path.trim_end_matches('/');
        if p.is_empty() { path } else { p }
    }
    records
        .iter()
        .any(|r| is_worker_live(r) && r["cwd"].as_str().is_some_and(|p| trim(p) == trim(checkout)))
}

#[cfg(test)]
mod tests;
