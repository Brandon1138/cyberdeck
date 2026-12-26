//! The Claude and Codex argv branches of domain/permission-resolution.
use super::{Result, error, extend};
use crate::jsjson;
use serde_json::Value;
use std::path::{Component, Path, PathBuf};

fn resolve(path: &str) -> Result<String> {
    let path = Path::new(path);
    let mut result = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir()?
    };
    for part in path.components() {
        match part {
            Component::ParentDir => {
                result.pop();
            }
            Component::CurDir => {}
            _ => result.push(part),
        }
    }
    Ok(result.to_string_lossy().into_owned())
}

fn roots(workspace: &Value) -> Result<Vec<String>> {
    let already = if workspace["provisioning"] == "worker-provisioned" {
        None
    } else {
        workspace["worktreePath"]
            .as_str()
            .map(resolve)
            .transpose()?
    };
    let mut roots = vec![];
    for root in workspace["writableRoots"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let root = resolve(root)?;
        if Some(&root) != already.as_ref() {
            roots.push(root);
        }
    }
    roots.sort_by(|a, b| jsjson::utf16_units(a).cmp(jsjson::utf16_units(b)));
    roots.dedup();
    Ok(roots)
}

pub(super) fn claude_mode(sandbox: &str, guest_mount: bool) -> Result<&'static str> {
    if sandbox != "workspace-write" && !(sandbox == "read-only" && guest_mount) {
        return Err(error(
            "PROVIDER_SANDBOX_UNSUPPORTED",
            "Claude Auto cannot enforce read-only on the host. Choose an OrbStack worker with a read-only workspace mount or a provider with a read-only sandbox.",
        ));
    }
    Ok("auto")
}

pub(super) fn add(
    args: &mut Vec<String>,
    provider: &str,
    session: &Value,
    guest_mount: bool,
) -> Result<()> {
    let sandbox = session["sandbox"].as_str().unwrap_or("read-only");
    let writes = sandbox == "workspace-write";
    let auto = session["approvalMode"] == "auto";
    let roots = roots(&session["workspace"])?;
    if !writes && !roots.is_empty() {
        return Err(error(
            "WRITABLE_ROOTS_REQUIRE_WORKSPACE_WRITE",
            format!(
                "Writable roots were requested for a read-only {provider} session: {}. A read-only sandbox cannot grant them; ask for sandbox workspace-write, or drop the roots.",
                roots.join(", ")
            ),
        ));
    }
    if provider == "claude" {
        extend(
            args,
            &["--permission-mode", claude_mode(sandbox, guest_mount)?],
        );
    } else if session["kind"] == "orchestrator" && writes && auto {
        args.push("--approve-for-me".into());
    } else {
        extend(
            args,
            &[
                "-s",
                if writes {
                    "workspace-write"
                } else {
                    "read-only"
                },
                "-a",
                if auto { "never" } else { "on-request" },
            ],
        );
    }
    for root in roots {
        extend(args, &["--add-dir", &root]);
    }
    Ok(())
}
