use super::*;
#[tokio::test]
async fn renewal_rechecks_durable_lease_and_reports_unavailable() {
    // A fake running container needs no process or backend interaction.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let broker = store::execution_id::open(root).unwrap();
    let path = root.join("worker-executions.jsonl");
    let row = json!({"schemaVersion":1,"ref":{"brokerId":broker,"executionId":PEER,"workerId":WORKER,
        "sessionId":WORKER,"generation":1,"executor":"orbstack-container","workspaceId":"/clone"},
        "request":{"executor":"orbstack-container","profile":"ordinary"},"phase":"running",
        "updatedAt":"2026-12-01T00:00:00.000Z","attemptDeadline":"2026-12-01T01:00:00.000Z"});
    fs::write(&path, jsjson::stringify(&row).unwrap() + "\n").unwrap();
    // Exercise install_execution and bind_execution with host-only config.
    // The durable running row stands in for the external container.
    let mut reg = MethodRegistry::for_catalog(
        &AppPaths {
            app_state_directory: root.into(),
            broker_socket_path: root.join("unused"),
        },
        None,
        Some((store::SessionStore::new(root), vec![])),
        Some(json!({})),
        None,
    )
    .unwrap();
    let runtime = reg.execution().unwrap();
    let store = &runtime.executions.store;
    let service = Service::new(reg.reads(Arc::new(ReadContext {
        state_dir: root.to_owned(),
    })));
    let mut row = std::str::from_utf8(EXPECTED)
        .unwrap()
        .lines()
        .map(|line| jsjson::parse(line).unwrap())
        .find(|r| {
            r["subjects"][0]["subjectId"] == WORKER
                && r["subjects"][0]["lease"]["state"] == "active"
        })
        .unwrap();
    let expires = "2099-01-01T00:00:00.000Z";
    row["subjects"][0]["lease"]["expiresAt"] = expires.into();
    fs::create_dir_all(root.join("orchestration")).unwrap();
    fs::write(root.join(LOG), jsjson::stringify(&row).unwrap() + "\n").unwrap();
    let lease = &row["subjects"][0]["lease"];
    let valid = json!({"sessionId":WORKER,"leaseVersion":lease["version"],"leaseExpiresAt":expires,"controllerId":lease["controller"]["controllerId"]});
    let service = Arc::new(service);
    let renew = |input: Value| {
        let s = service.clone();
        tokio::task::spawn_blocking(move || s.hooks.renew_execution(&input))
    };
    for (field, wrong) in [
        ("leaseVersion", json!(99)),
        ("controllerId", json!("superseded")),
        ("leaseExpiresAt", json!("2098-01-01T00:00:00.000Z")),
    ] {
        let mut stale = valid.clone();
        stale[field] = wrong;
        assert_eq!(renew(stale).await.unwrap(), "not-running");
    }
    assert!(
        store
            .get(WORKER)
            .unwrap()
            .get("renewedLeaseExpiresAt")
            .is_none()
    );
    assert_eq!(renew(valid.clone()).await.unwrap(), "renewed");
    assert_eq!(store.get(WORKER).unwrap()["renewedLeaseExpiresAt"], expires);
    assert_eq!(renew(valid.clone()).await.unwrap(), "not-running");
    let newer = "2099-01-02T00:00:00.000Z";
    row["subjects"][0]["lease"]["expiresAt"] = newer.into();
    fs::write(root.join(LOG), jsjson::stringify(&row).unwrap() + "\n").unwrap();
    fs::rename(&path, root.join("saved")).unwrap();
    fs::create_dir(&path).unwrap();
    let mut next = valid;
    next["leaseExpiresAt"] = newer.into();
    assert_eq!(renew(next).await.unwrap(), "unavailable");
    assert_eq!(store.get(WORKER).unwrap()["renewedLeaseExpiresAt"], expires);
    reg.sessions().unwrap().shutdown().await.unwrap();
    runtime.close().await;
}
