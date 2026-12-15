//! `src/broker/app-paths.ts`. Resolving a path never creates or probes it.
use nix::unistd::getuid;
use std::env;
use std::io;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub broker_socket_path: PathBuf,
    pub app_state_directory: PathBuf,
}

impl AppPaths {
    pub fn from_env() -> io::Result<Self> {
        let home =
            env::home_dir().ok_or_else(|| io::Error::other("Cannot resolve home directory"))?;
        let mut paths = resolve_app_paths(
            env::consts::OS,
            &home,
            env::var_os("XDG_STATE_HOME").as_deref().map(Path::new),
            Some(getuid().as_raw()),
        );
        if let Some(socket) = socket_override(env::var_os("CYBERDECK_BROKER_SOCKET").as_deref()) {
            paths.broker_socket_path = socket;
        }
        Ok(paths)
    }

    pub fn broker_config_path(&self) -> PathBuf {
        self.app_state_directory.join("config.json")
    }

    pub fn broker_log_path(&self) -> PathBuf {
        self.app_state_directory.join("broker.log")
    }

    pub fn broker_lock_path(&self) -> PathBuf {
        self.app_state_directory.join("broker.lock.sqlite")
    }

    pub fn events_path(&self) -> PathBuf {
        self.app_state_directory.join("events.jsonl")
    }

    pub fn activity_directory(&self) -> PathBuf {
        self.app_state_directory.join("activity")
    }

    pub fn native_cursors_directory(&self) -> PathBuf {
        self.activity_directory().join("native-cursors")
    }

    pub fn telemetry_budget_path(&self) -> PathBuf {
        self.activity_directory().join("telemetry-budget.json")
    }

    pub fn containers_directory(&self) -> PathBuf {
        self.app_state_directory.join("containers")
    }
}

pub fn resolve_app_paths(
    platform: &str,
    home: &Path,
    xdg_state_home: Option<&Path>,
    uid: Option<u32>,
) -> AppPaths {
    let directory = if platform == "linux" {
        xdg_state_home
            .filter(|value| value.is_absolute())
            .map_or_else(|| home.join(".local/state"), Path::to_owned)
            .join("cyberdeck")
    } else {
        home.join("Library/Application Support/Cyberdeck")
    };
    let user = uid.map_or_else(|| "user".to_owned(), |id| id.to_string());
    AppPaths {
        broker_socket_path: format!("/tmp/cyberdeck-{user}.sock").into(),
        app_state_directory: normalize(&directory),
    }
}

/// `brokerSocketOverride` in app-paths.ts: an absolute CYBERDECK_BROKER_SOCKET isolates the broker
/// socket the same way for the TS CLI and this binary; relative or empty values are ignored.
pub fn socket_override(value: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    value
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .map(Path::to_owned)
}

// Node path.join resolves ".." lexically, even when the path doesn't exist.
fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if result.file_name().is_some() => {
                result.pop();
            }
            Component::ParentDir if result.has_root() => {}
            other => result.push(other),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::{Value, json};

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Input {
        platform: String,
        home_directory: PathBuf,
        environment: Value,
        uid: Option<u32>,
    }

    #[derive(Deserialize)]
    struct Case {
        input: Input,
        expected: Value,
    }

    #[test]
    fn socket_override_accepts_only_absolute_paths() {
        use std::ffi::OsStr;
        assert_eq!(
            socket_override(Some(OsStr::new("/tmp/x/broker.sock"))),
            Some(PathBuf::from("/tmp/x/broker.sock"))
        );
        assert_eq!(socket_override(Some(OsStr::new("rel/broker.sock"))), None);
        assert_eq!(socket_override(Some(OsStr::new(""))), None);
        assert_eq!(socket_override(None), None);
    }

    #[test]
    fn matches_node_path_oracle() {
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../../tests/fixtures/paths-oracle.json")).unwrap();
        assert!(!cases.is_empty());
        for Case { input, expected } in cases {
            let paths = resolve_app_paths(
                &input.platform,
                &input.home_directory,
                input.environment["XDG_STATE_HOME"].as_str().map(Path::new),
                input.uid,
            );
            assert_eq!(
                json!({
                    "brokerSocketPath": paths.broker_socket_path,
                    "appStateDirectory": paths.app_state_directory,
                    "brokerConfigPath": paths.broker_config_path(),
                    "brokerLogPath": paths.broker_log_path(),
                    "brokerLockPath": paths.broker_lock_path(),
                    "eventsPath": paths.events_path(),
                    "activityDirectory": paths.activity_directory(),
                    "nativeCursorsDirectory": paths.native_cursors_directory(),
                    "telemetryBudgetPath": paths.telemetry_budget_path(),
                    "containersDirectory": paths.containers_directory(),
                }),
                expected
            );
        }
    }
}
