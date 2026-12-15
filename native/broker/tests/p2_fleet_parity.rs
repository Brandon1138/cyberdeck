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
    for field in ["eventId", "id", "persistedAt", "updatedAt", "occurredAt"] {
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
    let input = jsjson::parse(fixture).unwrap();
    let root = t.path();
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
                    assert_eq!(jsjson::parse(&got).unwrap(), call["result"], "{name}");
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
