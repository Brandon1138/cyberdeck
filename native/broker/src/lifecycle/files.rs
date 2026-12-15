//! The two lifecycle files needed before the independent store port lands.
//! Mirror journal-exclusivity.ts, private-files.ts, and journal.ts.
use crate::BrokerError;
use crate::paths::AppPaths;
use rusqlite::{Connection, ErrorCode};
use serde_json::{Value, json};
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::Write;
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

pub(super) fn journal(paths: &AppPaths, event_type: &str, data: Value) -> Result<(), BrokerError> {
    let occurred_at = OffsetDateTime::now_utc().format(format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    ))?;
    let mut line = crate::jsjson::stringify(&json!({
        "id":Uuid::new_v4(), "type":event_type, "occurredAt":occurred_at, "data":data
    }))?
    .into_bytes();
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
