//! The two lifecycle files needed before the independent store port lands.
//! Mirror journal-exclusivity.ts, private-files.ts, and journal.ts.
use crate::BrokerError;
use crate::paths::AppPaths;
use rusqlite::{Connection, ErrorCode};
use serde_json::{Value, json};
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{BufReader, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;
use time::{OffsetDateTime, macros::format_description};
use uuid::Uuid;

pub(super) struct BrokerLock {
    _connection: Connection,
}

fn private_directory(path: &Path) -> std::io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    fs::set_permissions(path, Permissions::from_mode(0o700))
}

impl BrokerLock {
    pub(super) fn acquire(paths: &AppPaths) -> Result<Self, BrokerError> {
        private_directory(&paths.app_state_directory)?;
        let path = paths.broker_lock_path();
        // Only SQLite may open/close this inode: closing an unrelated fd can
        // release the process's POSIX locks. Node uses a zero busy timeout.
        let connection = Connection::open(&path)?;
        fs::set_permissions(&path, Permissions::from_mode(0o600))?;
        connection.busy_timeout(Duration::ZERO)?;
        if let Err(error) = connection.execute_batch("BEGIN IMMEDIATE") {
            if matches!(
                error.sqlite_error_code(),
                Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
            ) {
                return Err(BrokerError::AlreadyRunning);
            }
            return Err(error.into());
        }
        Ok(Self {
            _connection: connection,
        })
    }
}

// src/domain/limits.ts. The rest of BrokerRuntimeConfig belongs to the stores
// and runtime that consume it. Explicit null disables the worker limit.
const DEFAULT_MAX_CONCURRENT_WORKERS: u64 = 64;

pub(super) fn worker_ceiling(path: &Path) -> Result<Option<u64>, BrokerError> {
    let source = match File::open(path) {
        Ok(source) => source,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(Some(DEFAULT_MAX_CONCURRENT_WORKERS));
        }
        Err(error) => return Err(error.into()),
    };
    let invalid = || BrokerError::InvalidConfig(path.to_owned());
    let config: Value = serde_json::from_reader(BufReader::new(source)).map_err(|_| invalid())?;
    match config
        .as_object()
        .ok_or_else(invalid)?
        .get("maxConcurrentWorkers")
    {
        None => Ok(Some(DEFAULT_MAX_CONCURRENT_WORKERS)),
        Some(Value::Null) => Ok(None),
        Some(number) => {
            let value = number.as_f64().ok_or_else(invalid)?;
            if value.fract() != 0.0 || !(1.0..=9_007_199_254_740_991.0).contains(&value) {
                return Err(invalid());
            }
            Ok(Some(value as u64))
        }
    }
}

pub(super) fn journal(paths: &AppPaths, event_type: &str, data: Value) -> Result<(), BrokerError> {
    let occurred_at = OffsetDateTime::now_utc().format(format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    ))?;
    let mut line = serde_json::to_vec(&json!({
        "id":Uuid::new_v4(), "type":event_type, "occurredAt":occurred_at, "data":data
    }))?;
    line.push(b'\n');
    private_directory(&paths.app_state_directory)?;
    let mut output = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(paths.events_path())?;
    if output.metadata()?.permissions().mode() & 0o7777 != 0o600 {
        output.set_permissions(Permissions::from_mode(0o600))?;
    }
    // Like Journal.append, one append and close, no fsync for events.jsonl.
    output.write_all(&line)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn fixture() -> (tempfile::TempDir, AppPaths) {
        let root = tempfile::tempdir().unwrap();
        let paths = AppPaths {
            broker_socket_path: root.path().join("broker.sock"),
            app_state_directory: root.path().join("state"),
        };
        (root, paths)
    }

    #[test]
    fn immediate_lock_repairs_modes_and_releases_on_drop() {
        let (_root, paths) = fixture();
        fs::create_dir(&paths.app_state_directory).unwrap();
        fs::set_permissions(&paths.app_state_directory, Permissions::from_mode(0o755)).unwrap();
        fs::write(paths.broker_lock_path(), []).unwrap();
        fs::set_permissions(paths.broker_lock_path(), Permissions::from_mode(0o644)).unwrap();
        let held = BrokerLock::acquire(&paths).unwrap();
        assert_eq!(
            fs::metadata(&paths.app_state_directory).unwrap().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(paths.broker_lock_path()).unwrap().mode() & 0o777,
            0o600
        );
        assert!(matches!(
            BrokerLock::acquire(&paths),
            Err(BrokerError::AlreadyRunning)
        ));
        drop(held);
        let _again = BrokerLock::acquire(&paths).unwrap();
    }

    #[test]
    fn ceiling_accepts_missing_nullable_and_positive_safe_int_only() {
        let (_root, paths) = fixture();
        fs::create_dir(&paths.app_state_directory).unwrap();
        let path = paths.broker_config_path();
        assert_eq!(worker_ceiling(&path).unwrap(), Some(64));
        for (input, expected) in [
            ("{}", Some(64)),
            (r#"{"maxConcurrentWorkers":null}"#, None),
            (r#"{"maxConcurrentWorkers":3.0}"#, Some(3)),
        ] {
            fs::write(&path, input).unwrap();
            assert_eq!(worker_ceiling(&path).unwrap(), expected);
        }
        for invalid in [
            "null",
            "[]",
            "{",
            r#"{"maxConcurrentWorkers":0}"#,
            r#"{"maxConcurrentWorkers":1.5}"#,
            r#"{"maxConcurrentWorkers":"5"}"#,
            r#"{"maxConcurrentWorkers":9007199254740992}"#,
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(matches!(
                worker_ceiling(&path),
                Err(BrokerError::InvalidConfig(_))
            ));
        }
    }

    #[test]
    fn journal_appends_in_ts_order_with_private_mode_and_millisecond_dates() {
        let (_root, paths) = fixture();
        fs::create_dir(&paths.app_state_directory).unwrap();
        fs::write(paths.events_path(), "older\n").unwrap();
        fs::set_permissions(paths.events_path(), Permissions::from_mode(0o644)).unwrap();
        journal(
            &paths,
            "broker.started",
            json!({"socketPath":"/tmp/test","pid":17}),
        )
        .unwrap();
        journal(
            &paths,
            "broker.shutdown",
            json!({"reason":"request","pid":17}),
        )
        .unwrap();
        let content = fs::read_to_string(paths.events_path()).unwrap();
        assert!(content.starts_with("older\n"));
        assert!(content.ends_with('\n'));
        assert_eq!(content.lines().count(), 3);
        assert_eq!(
            fs::metadata(paths.events_path()).unwrap().mode() & 0o777,
            0o600
        );
        for line in content.lines().skip(1) {
            let event: Value = serde_json::from_str(line).unwrap();
            let id = Uuid::parse_str(event["id"].as_str().unwrap()).unwrap();
            assert_eq!(id.get_version_num(), 4);
            let date = event["occurredAt"].as_str().unwrap();
            assert_eq!(date.len(), 24);
            assert!(date.ends_with('Z'));
            assert_eq!(
                line,
                format!(
                    r#"{{"id":"{id}","type":{},"occurredAt":"{date}","data":{}}}"#,
                    event["type"], event["data"]
                )
            );
        }
    }
}
