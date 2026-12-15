//! Keep SQLite ownership until the last in-flight write and socket close.
use crate::{
    BrokerError,
    paths::AppPaths,
    store::{Journal, files},
};
use serde_json::{Value, json};
use time::{OffsetDateTime, macros::format_description};
use uuid::Uuid;

pub(super) struct BrokerLock {
    _connection: parking_lot::Mutex<rusqlite::Connection>,
}

impl BrokerLock {
    pub(super) fn acquire(paths: &AppPaths) -> Result<Self, BrokerError> {
        let connection = files::try_acquire_file_lock(&paths.broker_lock_path())?
            .ok_or(BrokerError::AlreadyRunning)?;
        Ok(Self {
            _connection: parking_lot::Mutex::new(connection),
        })
    }
}

pub(super) fn journal(paths: &AppPaths, event_type: &str, data: Value) -> Result<(), BrokerError> {
    let occurred_at = OffsetDateTime::now_utc().format(format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    ))?;
    Journal::new(&paths.app_state_directory).append(&json!({
        "id":Uuid::new_v4(), "type":event_type, "occurredAt":occurred_at, "data":data
    }))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{self, Permissions},
        os::unix::fs::{MetadataExt, PermissionsExt},
    };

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
            let event: Value = crate::jsjson::parse(line).unwrap();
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
