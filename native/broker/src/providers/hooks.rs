use super::CyberdeckMcpLaunch;
use std::path::Path;

pub const NOTICE_HOOK_TIMEOUT_SECONDS: u8 = 2;

pub struct HookCommand<'a> {
    pub mcp: &'a CyberdeckMcpLaunch,
    pub session_id: &'a str,
    pub state_directory: &'a str,
}
pub fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./:@-".contains(&b))
    {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}
pub fn command_line(args: &[&str]) -> String {
    args.iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}
pub fn notice_hook_entry_path(cli_path: &str) -> String {
    let path = Path::new(cli_path);
    let ext = path
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
        .unwrap_or_default();
    let mut result = std::path::PathBuf::new();
    for component in path.parent().unwrap_or(Path::new("")).components() {
        use std::path::Component;
        match component {
            Component::CurDir => {}
            Component::ParentDir if result.file_name().is_some() => {
                result.pop();
            }
            Component::ParentDir if result.has_root() => {}
            _ => result.push(component),
        }
    }
    result
        .join("cli")
        .join(format!("notice-hook-entry{ext}"))
        .to_string_lossy()
        .into_owned()
}
pub fn notice_hook_command_line(command: &HookCommand<'_>, format: &str, event: &str) -> String {
    command_line(&[
        &command.mcp.node_path,
        &notice_hook_entry_path(&command.mcp.cli_path),
        "--actor-session",
        command.session_id,
        "--state-directory",
        command.state_directory,
        "--format",
        format,
        "--event",
        event,
    ])
}
