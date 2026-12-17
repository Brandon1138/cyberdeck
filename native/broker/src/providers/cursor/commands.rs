use super::super::{
    Environment, LaunchSpec, ProviderError, Result, environment, field, instruction, resolve,
};
use serde_json::Value;
use std::path::Path;

fn writable_roots(workspace: &Value) -> Result<Vec<String>> {
    let granted = if workspace["provisioning"] != "worker-provisioned" {
        workspace["worktreePath"]
            .as_str()
            .map(|s| resolve(Path::new(s)))
            .transpose()?
    } else {
        None
    };
    let mut roots = vec![];
    if let Some(items) = workspace["writableRoots"].as_array() {
        for item in items {
            let path = resolve(Path::new(
                item.as_str()
                    .ok_or_else(|| ProviderError::new("Invalid workspace root"))?,
            ))?;
            if Some(&path) != granted.as_ref() {
                roots.push(path.to_string_lossy().into_owned());
            }
        }
    }
    roots.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    roots.dedup();
    Ok(roots)
}
fn safety(r: &Value, read_only_mode: &str) -> Result<Vec<String>> {
    let mut args = vec![
        "--workspace".into(),
        field(r, "cwd")?.into(),
        "--sandbox".into(),
        "enabled".into(),
    ];
    let roots = writable_roots(&r["workspace"])?;
    if r["sandbox"] != "workspace-write" {
        if !roots.is_empty() {
            return Err(ProviderError::coded(
                "WRITABLE_ROOTS_REQUIRE_WORKSPACE_WRITE",
                format!(
                    "Writable roots were requested for a read-only cursor session: {}. A read-only sandbox cannot grant them; ask for sandbox workspace-write, or drop the roots.",
                    roots.join(", ")
                ),
            ));
        }
        args.extend(["--mode".into(), read_only_mode.into()]);
    } else {
        for root in roots {
            args.extend(["--add-dir".into(), root]);
        }
    }
    Ok(args)
}
fn model(args: &mut Vec<String>, r: &Value) {
    if let Some(m) = r["model"].as_str() {
        args.extend(["--model".into(), m.into()]);
    }
}
fn command(
    r: &Value,
    args: Vec<String>,
    source: &Environment,
    pty: bool,
    mode: Option<&str>,
) -> Result<LaunchSpec> {
    let cwd = field(r, "cwd")?;
    let env = environment(
        source,
        cwd,
        pty,
        if pty { "session" } else { "worker" },
        mode,
    );
    Ok(LaunchSpec {
        executable: "agent".into(),
        cwd: cwd.into(),
        args,
        env,
        transport: None,
        sensitive_arg_indexes: vec![],
        stdin: None,
    })
}

pub fn build_interactive_command(
    r: &Value,
    source: &Environment,
    prompt: Option<&str>,
    chat_id: Option<&str>,
    plugin: Option<&str>,
) -> Result<LaunchSpec> {
    let mut args = safety(r, "plan")?;
    model(&mut args, r);
    if let Some(path) = plugin {
        args.extend(["--plugin-dir".into(), path.into()]);
    }
    if let Some(id) = chat_id {
        args.extend(["--resume".into(), id.into()]);
    }
    if let Some(s) = prompt {
        args.push(s.into());
    }
    command(r, args, source, true, None)
}

fn print_args() -> Vec<String> {
    vec![
        "--print".into(),
        "--output-format".into(),
        "stream-json".into(),
    ]
}
pub fn build_headless_command(
    r: &Value,
    source: &Environment,
    stream_partial_output: bool,
) -> Result<LaunchSpec> {
    let mut args = print_args();
    if stream_partial_output {
        args.push("--stream-partial-output".into());
    }
    args.extend(safety(r, "plan")?);
    model(&mut args, r);
    args.push(instruction(r)?);
    command(r, args, source, false, r["workerMode"].as_str())
}
pub fn build_scout_command(r: &Value, prompt: &str, source: &Environment) -> Result<LaunchSpec> {
    if r["profile"] != "scout" {
        return Err(ProviderError::new(
            "Cursor Scout command requires profile scout",
        ));
    }
    if r["sandbox"] != "read-only" {
        return Err(ProviderError::new(
            "Cursor Scout command requires read-only sandbox",
        ));
    }
    let mut args = print_args();
    args.extend(safety(r, "ask")?);
    args.push("--trust".into());
    model(&mut args, r);
    let sensitive = args.len();
    args.push(prompt.into());
    let mut spec = command(r, args, source, false, None)?;
    spec.transport = Some("pipe");
    spec.sensitive_arg_indexes.push(sensitive);
    Ok(spec)
}
