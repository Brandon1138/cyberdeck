//! Byte comparisons against actual TS stores and handlers. The oracle uses the
//! original JSONL lines. Only generated time/UUID values may be substituted.
use cyberdeck_broker::{
    jsjson,
    methods::sessions::{Model, compact_catalog_on_startup, handle, recover_catalog_on_startup},
    projection::{context::ReadContext, sessions::Sessions},
};
use serde_json::{Value, json};
use std::{collections::HashSet, fs, os::unix::fs::PermissionsExt, path::Path, sync::Arc};
use uuid::Uuid;

const FIRST: &str = "10000000-0000-4000-8000-000000000001";
const THIRD: &str = "10000000-0000-4000-8000-000000000003";

fn seed(root: &Path, entries: &Value) {
    for item in entries.as_array().unwrap() {
        let path = root.join(item["path"].as_str().unwrap());
        if let Some(body) = item["body"].as_str() {
            fs::write(&path, body.as_bytes()).unwrap()
        } else {
            fs::create_dir(&path).unwrap()
        }
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(item["mode"].as_u64().unwrap() as u32),
        )
        .unwrap();
    }
}

fn stable(s: &str) -> String {
    let mut body = s.to_owned();
    for field in [
        "eventId",
        "id",
        "persistedAt",
        "updatedAt",
        "occurredAt",
        "meaningfulUpdatedAt",
    ] {
        let prefix = format!("\"{field}\":\"");
        for (i, k) in s.match_indices(&prefix) {
            let rest = &s[i + k.len()..];
            let v = rest.split('"').next().unwrap();
            let marker = match field {
                "id" | "eventId" => {
                    if v.starts_with("10000000-0000-4000-8000-") {
                        continue;
                    }
                    assert_eq!(Uuid::parse_str(v).unwrap().get_version_num(), 4);
                    "<uuid>"
                }
                _ => {
                    if field == "occurredAt" && v.len() != 24 {
                        continue;
                    }
                    if matches!(
                        v,
                        "2099-01-01T00:00:00.000Z" | "2001-01-01T00:00:00.000Z" | "now"
                    ) {
                        continue;
                    }
                    assert!(
                        jsjson::date_parse_ms(v).is_some() && v.len() == 24 && v.ends_with('Z'),
                        "{v}"
                    );
                    "<now>"
                }
            };
            body = body.replace(&format!("{prefix}{v}\""), &format!("{prefix}{marker}\""));
        }
    }
    body
}

fn tree(root: &Path, dir: &Path, result: &mut Vec<Value>) {
    let mut paths: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    paths.sort();
    for path in paths {
        let info = path.symlink_metadata().unwrap();
        let mut item = json!({"path":path.strip_prefix(root).unwrap().to_str().unwrap(),"mode":info.permissions().mode()&0o7777});
        if let Some((prefix, ms)) = item["path"]
            .as_str()
            .unwrap()
            .split_once("worker-ledger-invalid-")
        {
            assert!(ms.parse::<u64>().unwrap() > 0);
            item["path"] = format!("{prefix}worker-ledger-invalid-<ms>").into();
        }
        if info.is_file() {
            item["body"] = stable(&fs::read_to_string(&path).unwrap()).into();
        } else {
            assert!(info.is_dir())
        }
        result.push(item);
        if info.is_dir() {
            tree(root, &path, result)
        }
    }
}

fn compare(fixture: &str, startup: bool) {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let input = jsjson::parse(&fixture.replace("<root>", root.to_str().unwrap())).unwrap();
    seed(root, &input["before"]);
    if startup {
        let mut store = cyberdeck_broker::store::SessionStore::new(root);
        let retained = compact_catalog_on_startup(
            &mut store,
            &json!({}),
            1767225600000,
            &HashSet::from([THIRD.into()]),
            false,
        )
        .unwrap();
        recover_catalog_on_startup(&mut store, &retained).unwrap();
    } else {
        let evidence = cyberdeck_broker::store::strigoi::StrigoiStore::new(root);
        if root.join("threads/semantic-transcript.jsonl").exists() {
            let startup = evidence.startup_evidence(|_| unreachable!());
            assert!(!startup.skip_destructive_retention);
            assert_eq!(
                startup.protected_session_ids.contains(FIRST),
                root.join("orchestration/strigoi/evidence-safety.json")
                    .exists()
            );
        }
        let sessions = Arc::new(
            Sessions::open(Arc::new(ReadContext {
                state_dir: root.to_owned(),
            }))
            .unwrap(),
        );
        let model = Model::writable(sessions.clone());
        for call in input["answers"].as_array().unwrap() {
            let name = call["method"].as_str().unwrap();
            match handle(&model, name, &call["params"]) {
                Ok(result) => {
                    assert!(call.get("error").is_none(), "{name} expected error: {call}");
                    let got = stable(&jsjson::stringify(&result).unwrap());
                    assert_eq!(got, jsjson::stringify(&call["result"]).unwrap(), "{name}");
                }
                Err(error) => {
                    assert_eq!(
                        json!({"code":error.code,"message":error.message}),
                        call["error"],
                        "{name}"
                    );
                }
            }
        }
        assert_eq!(sessions.cursor(), 0);
        if root.join("worker-executions.jsonl").exists() {
            let health = handle(&model, "execution.health", &Value::Null).unwrap();
            assert_eq!(health["retainedFailures"][0]["sessionId"], FIRST);
        }
        if input["answers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["method"] == "session.delete" && c["result"]["deleted"] == true)
        {
            assert_eq!(
                handle(&model, "session.togglePin", &json!({"sessionId":FIRST}))
                    .unwrap_err()
                    .code,
                "SESSION_NOT_FOUND"
            );
            let changes = handle(&model, "thread.changes", &json!({"afterCursor":15})).unwrap();
            assert!(
                jsjson::stringify(&changes)
                    .unwrap()
                    .contains("turn ledger retired")
            );
        }
    }
    let mut actual = vec![];
    tree(root, root, &mut actual);
    let expected = input["after"].as_array().unwrap();
    assert_eq!(actual.len(), expected.len());
    for (got, want) in actual.iter().zip(expected) {
        assert_eq!(got["path"], want["path"]);
        assert_eq!(got["mode"], want["mode"], "mode of {}", want["path"]);
        assert_eq!(got["body"], want["body"], "bytes of {}", want["path"]);
    }
}

#[test]
fn edits_and_reorder() {
    compare(include_str!("oracles/p2-fleet/edits.json"), false)
}
#[test]
fn preferences_and_conditional_clear() {
    compare(include_str!("oracles/p2-fleet/fleet.json"), false)
}
#[test]
fn delete_with_children_parent_scout_bindings_and_ledger() {
    compare(include_str!("oracles/p2-fleet/delete.json"), false)
}
#[test]
fn retention_respects_pins_and_retires_artifacts() {
    compare(include_str!("oracles/p2-fleet/retention.json"), true)
}
#[test]
fn catalog_torn_tail_rewritten_before_append() {
    compare(include_str!("oracles/p2-fleet/tail.json"), false)
}
#[test]
fn startup_compacts_small_high_ratio_catalog() {
    compare(include_str!("oracles/p2-fleet/compact.json"), true)
}
#[test]
fn zod_and_registry_errors() {
    compare(include_str!("oracles/p2-fleet/errors.json"), false)
}

#[test]
fn unavailable_container_keeps_the_session_and_appends_recovery_failure() {
    compare(include_str!("oracles/p2-fleet/container.json"), false)
}

#[test]
fn recovery_persists_only_changed_lifecycle_records() {
    compare(include_str!("oracles/p2-fleet/recovery.json"), true)
}

#[test]
fn mixed_legacy_pin_order() {
    compare(include_str!("oracles/p2-fleet/mixed.json"), false)
}

#[test]
fn unpin_list_reattach_and_repin_before_sweep() {
    compare(include_str!("oracles/p2-fleet/unpin.json"), false)
}

#[test]
fn non_bmp_launch_args() {
    compare(include_str!("oracles/p2-fleet/unicode.json"), false)
}

#[test]
fn retained_scout_report_recovered_durably() {
    compare(include_str!("oracles/p2-fleet/scout.json"), true)
}

#[test]
fn node_open_error() {
    compare(include_str!("oracles/p2-fleet/io.json"), false)
}

#[test]
fn interrupted_deletion_retries_and_quarantines_ledger() {
    compare(include_str!("oracles/p2-fleet/retry.json"), false)
}

fn writable(root: &Path) -> Model {
    let sessions = Sessions::open(Arc::new(ReadContext {
        state_dir: root.to_owned(),
    }))
    .unwrap();
    Model::writable(Arc::new(sessions))
}

#[test]
fn retained_snapshot_rename_and_delete_use_the_same_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = jsjson::parse(include_str!("oracles/p2-fleet/edits.json")).unwrap();
    seed(dir.path(), &fixture["before"]);
    let model = writable(dir.path());
    let snapshot = |params| handle(&model, "fleet.snapshot", &params).unwrap();
    let full = snapshot(json!({}));
    let epoch = full["version"]
        .as_str()
        .unwrap()
        .strip_suffix(":1")
        .unwrap();
    handle(
        &model,
        "session.rename",
        &json!({"sessionId":FIRST,"name":"renamed"}),
    )
    .unwrap();
    let rename = snapshot(json!({"version":full["version"]}));
    assert_eq!(rename["kind"], "delta");
    assert_eq!(rename["baseVersion"], full["version"]);
    assert_eq!(rename["version"], format!("{epoch}:2"));
    assert_eq!(rename["upsert"].as_array().unwrap().len(), 1);
    assert_eq!(rename["upsert"][0]["record"]["name"], "renamed");
    assert!(rename.get("order").is_none());
    handle(&model, "session.delete", &json!({"sessionId":FIRST})).unwrap();
    let deletion = snapshot(json!({"version":rename["version"]}));
    assert_eq!(deletion["version"], format!("{epoch}:3"));
    assert_eq!(deletion["kind"], "delta");
    assert_eq!(deletion["baseVersion"], rename["version"]);
    assert_eq!(deletion["upsert"], json!([]));
    assert_eq!(deletion["remove"], json!([FIRST]));
    assert_eq!(
        deletion["order"],
        json!([full["snapshot"]["threads"][1]["record"]["id"], THIRD])
    );
}

#[test]
fn failed_callback_keeps_pending_intent_until_restart_and_retry() {
    use cyberdeck_broker::{lifecycle::Startup, paths::AppPaths, store::strigoi::StrigoiStore};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let fixture = jsjson::parse(include_str!("oracles/p2-fleet/delete.json")).unwrap();
    seed(root, &fixture["before"]);
    let events = root.join("events.jsonl");
    fs::create_dir(&events).unwrap();
    let delete = |m: &Model| handle(m, "session.delete", &json!({"sessionId":FIRST}));
    let phase =
        || StrigoiStore::new(root).evidence_safety().unwrap()["deletions"][0]["phase"].clone();
    assert!(delete(&writable(root)).is_err());
    assert_eq!(phase(), "pending");
    fs::remove_dir(events).unwrap();
    let paths = AppPaths {
        app_state_directory: root.to_owned(),
        broker_socket_path: root.join("unused.sock"),
    };
    let startup = Startup::recover(paths).unwrap();
    assert_eq!(phase(), "pending");
    drop(startup);
    delete(&writable(root)).unwrap();
    assert_eq!(phase(), "complete");
    let rows = cyberdeck_broker::store::SessionStore::new(root)
        .load()
        .unwrap();
    assert!(rows.iter().all(|r| r["id"] != FIRST));
}

#[test]
fn ordinary_reset_notifies_before_detaching_children() {
    use cyberdeck_broker::store::{OrchestratorStore, SessionStore, strigoi::StrigoiStore};
    use sha2::{Digest, Sha256};
    for fail in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let fixture = jsjson::parse(include_str!("oracles/p2-fleet/edits.json")).unwrap();
        seed(root, &fixture["before"]);
        let mut store = SessionStore::new(root);
        let mut rows = store.load().unwrap();
        rows[0]["parentSessionId"] = THIRD.into();
        rows[2]["childIds"] = json!([FIRST]);
        store.put(&rows[0]).unwrap();
        store.put(&rows[2]).unwrap();
        let mut binding = jsjson::parse_slice(
            include_bytes!("fixtures/store/ts/orchestration/bindings.jsonl")
                .split(|c| *c == b'\n')
                .next()
                .unwrap(),
        )
        .unwrap();
        binding["sessionId"] = THIRD.into();
        binding["grant"]["subjectSessionId"] = THIRD.into();
        OrchestratorStore::new(root).put(&binding).unwrap();
        let m = writable(root);
        let owners = || handle(&m, "fleet.orchestratorOwnership", &json!({})).unwrap();
        let before = owners();
        assert_eq!(before[0]["sessionId"], THIRD);
        if fail {
            let hash = hex::encode(Sha256::digest(before[0]["controllerId"].as_str().unwrap()));
            let attention = root.join("orchestration/attention-v1");
            fs::create_dir_all(&attention).unwrap();
            fs::write(attention.join(format!("{hash}.json")), "broken").unwrap();
        }
        let result = handle(&m, "session.delete", &json!({"sessionId":THIRD}));
        assert_eq!(owners(), json!([]));
        let log = fs::read_to_string(root.join("orchestration/bindings.jsonl")).unwrap();
        let reset = jsjson::parse(log.lines().last().unwrap()).unwrap();
        assert_eq!(reset["recordType"], "reset");
        assert_eq!(reset["key"], binding["key"]);
        assert!(reset["resetAt"].is_string());
        let rows = store.load().unwrap();
        if fail {
            assert_eq!(result.unwrap_err().code, "ATTENTION_CORRUPT");
            assert_eq!(rows[0]["parentSessionId"], THIRD);
            assert_eq!(rows.len(), 3);
            assert_eq!(
                StrigoiStore::new(root).evidence_safety().unwrap()["deletions"][0]["phase"],
                "pending"
            );
        } else {
            assert_eq!(result.unwrap(), json!({"deleted":true}));
            assert!(rows[0].get("parentSessionId").is_none());
            assert_eq!(rows.len(), 2);
        }
    }
}
