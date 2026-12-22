pub mod commands;
pub mod dispatch_adapter;
pub mod input;
pub mod mcp_hosting;
pub mod mcp_isolation;
pub mod run_everything;
pub mod session_adapter;
pub mod stream_codec;
pub mod workspace_state;
pub use session_adapter::CursorProviderAdapter;
pub const PROVIDER_DESCRIPTOR: (&str, &str) = ("cursor", "Cursor Agent");

/// Never submit a legacy Cursor command or Scout grant to the unified Grok executable.
fn require_cursor(env: &super::Environment) -> super::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let Some(path) = env.get("PATH") else {
        return Ok(());
    };
    let identity = |name: &str| {
        std::env::split_paths(path)
            .filter(|p| p.is_absolute())
            .find_map(|dir| {
                let m = std::fs::metadata(dir.join(name)).ok()?;
                (m.is_file() && m.mode() & 0o111 != 0).then(|| (m.dev(), m.ino()))
            })
    };
    if let Some(id) = identity("agent")
        && Some(id) == identity("grok")
    {
        return Err(super::ProviderError::coded(
            "PROVIDER_EXECUTABLE_MISMATCH",
            "agent resolves to Grok Build. Choose grok with a current model ID. Cursor pins and Scout grants cannot be reused.",
        ));
    }
    Ok(())
}

#[test]
fn cursor_refuses_a_unified_agent_host() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let host = dir.path().join("agent-host");
    std::fs::write(&host, b"fixture").unwrap();
    std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o700)).unwrap();
    let env = super::Environment::from([("PATH".into(), dir.path().display().to_string())]);
    symlink(&host, dir.path().join("agent")).unwrap();
    assert!(require_cursor(&env).is_ok());
    symlink(&host, dir.path().join("grok")).unwrap();
    assert_eq!(
        require_cursor(&env).unwrap_err().code,
        Some("PROVIDER_EXECUTABLE_MISMATCH")
    );
}
#[cfg(test)]
mod parity;
