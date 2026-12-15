use super::*;
use crate::jsjson;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::tempdir;
const REPO: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const ACTOR: &str = "00000000-0000-4000-8000-000000000003";
fn model(path: &Path) -> Agents {
    Agents::new(crate::projection::shared::Shared::new(Arc::new(
        ReadContext {
            state_dir: path.to_owned(),
        },
    )))
}
fn snapshot(root: &Path) -> BTreeMap<PathBuf, (u32, u64, String)> {
    use std::os::unix::fs::MetadataExt;
    let mut rows = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = path.symlink_metadata().unwrap();
            let hash = if meta.is_dir() {
                dirs.push(path.clone());
                String::new()
            } else {
                assert!(meta.is_file());
                hex::encode(Sha256::digest(fs::read(&path).unwrap()))
            };
            rows.insert(path, (meta.mode(), meta.len(), hash));
        }
    }
    rows
}
fn copy_dir(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for e in fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let target = dst.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &target)
        } else {
            fs::copy(e.path(), target).unwrap();
        }
    }
}
#[test]
fn r2_ts_projections_and_peer_authority() {
    let temp = tempdir().unwrap();
    let dir = temp.path();
    copy_dir(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/store/ts")
            .as_path(),
        dir,
    );
    fs::write(
        dir.join("config.json"),
        r#"{"threadRetention":{"maxAgeDays":null}}"#,
    )
    .unwrap();
    let expected: Value =
        jsjson::parse_slice(&fs::read(dir.join("expected.json")).unwrap()).unwrap();
    let before = snapshot(dir);
    let model = model(dir);
    let peer = &expected["bindings"][1]["sessionId"];
    assert_eq!(
        describe(&model, &json!({"actorSessionId":peer})).unwrap()["familyKey"],
        expected["bindings"][1]["key"]
    );
    assert_eq!(
        instructions(&model, &json!({})).unwrap(),
        expected["instructions"]["all"]
    );
    assert_eq!(
        resident(&model, &json!({})).unwrap()["state"],
        expected["resident"]["state"]
    );
    assert_eq!(
        threads(&model, &json!({"actorSessionId":peer}))
            .unwrap_err()
            .code,
        "CAPABILITY_DENIED"
    );
    let page = events(&model, &json!({"actorSessionId":peer,"view":"resolved"})).unwrap();
    assert_eq!(page["returned"], 1);
    assert_eq!(page["events"][0]["kind"], "EXCEPTION");
    assert_eq!(page["nextCursor"], 5);
    assert_eq!(page["state"][0]["lastOrdinal"], 5);
    assert!(page.get("handoffs").is_none());
    assert_eq!(
        peek(&model, &json!({"actorSessionId":peer})).unwrap(),
        json!({})
    );
    let target = &expected["sessions"][1]["id"];
    let page = thread(
        &model,
        &json!({"actorSessionId":ACTOR,"sessionId":target,"limit":1}),
    )
    .unwrap();
    assert_eq!(page["events"][0], expected["threads"]["all"]["events"][0]);
    assert_eq!(
        thread(&model, &json!({"actorSessionId":ACTOR,"sessionId":target}))
            .unwrap_err()
            .code,
        "STALE_THREAD_CURSOR"
    );
    assert_eq!(snapshot(dir), before);
}

#[test]
fn mixed_calls_reject_before_replay() {
    let temp = tempdir().unwrap();
    let model = model(temp.path());
    for request in [
        json!({"actorSessionId":ACTOR,"acknowledgeThrough":0}),
        json!({"actorSessionId":ACTOR,"attentionEpoch":ACTOR,"attentionReceiptId":ACTOR}),
    ] {
        assert_eq!(
            notifications(&model, &request).unwrap_err().code,
            "METHOD_NOT_FOUND"
        );
    }
    assert_eq!(
        events(
            &model,
            &json!({"actorSessionId":ACTOR,"acknowledgeHandoffIds":[ACTOR]})
        )
        .unwrap_err()
        .code,
        "METHOD_NOT_FOUND"
    );
    assert_eq!(
        notifications(
            &model,
            &json!({"actorSessionId":ACTOR,"attentionReceiptId":ACTOR})
        )
        .unwrap_err()
        .code,
        "INVALID_REQUEST"
    );
    assert!(snapshot(temp.path()).is_empty());
}

#[test]
fn zod_paths_defaults_stripping_and_strict_objects() {
    let parsed = params::parse(
        "agent.thread.list",
        &json!({"actorSessionId":ACTOR,"unknown":true}),
    )
    .unwrap();
    assert_eq!(
        parsed,
        json!({"actorSessionId":ACTOR,"view":"status","limit":50,"cursor":0})
    );
    let err = params::parse(
        "agent.thread.read",
        &json!({"actorSessionId":"x","continuation":{"byteOffset":0}}),
    )
    .unwrap_err();
    let issues: Value = jsjson::parse(&err.message).unwrap();
    assert_eq!(issues[0]["format"], "uuid");
    assert_eq!(issues[3]["path"], json!(["continuation", "byteOffset"]));
    assert_eq!(issues[3]["inclusive"], false);
    assert_eq!(issues[5]["path"], json!(["sessionId"]));
    let err = params::parse("strigoi.inspect", &json!({"unknown":true})).unwrap_err();
    assert!(err.message.contains("unrecognized_keys"));
}

fn node(script: &str, args: &[&str]) -> Vec<u8> {
    let out = Command::new("node")
        .current_dir(REPO)
        .args(["--import", "tsx", "--input-type=module", "-e", script])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

// Host-independent, socket-free comparison against the real TS seed builder
// and B2 normalizer. Explicit opt-in so cargo test also works without Node.
#[test]
#[ignore = "requires installed TS dependencies"]
fn b2_all_agent_goldens() {
    let golden = Path::new(REPO).join("test/fixtures/broker-parity/golden");
    let temp = tempdir().unwrap();
    let root = temp.path().to_str().unwrap();
    node(
        r#"
        import {withSeed} from './scripts/broker-parity/fixtures.ts';
        import {cp} from 'node:fs/promises';
        for(const seed of ['small','big','archive','empty']){
            await withSeed(seed, async ({state}) => cp(state, process.argv[1]+'/'+seed, {recursive:true}));
        }
    "#,
        &[root],
    );
    let before = snapshot(temp.path());
    let mut methods = BTreeSet::new();
    let mut actual = BTreeMap::new();
    let mut expected = BTreeMap::new();
    for entry in fs::read_dir(golden).unwrap() {
        let entry = entry.unwrap();
        let data: Value = jsjson::parse_slice(&fs::read(entry.path()).unwrap()).unwrap();
        let scenario = &data["scenario"];
        if scenario["phase"] != 1 {
            continue;
        }
        let model = model(&temp.path().join(scenario["seed"].as_str().unwrap()));
        let mut i = 0;
        for req in scenario["requests"].as_array().unwrap() {
            let name = req["method"].as_str().unwrap();
            for _ in 0..req["concurrency"].as_u64().unwrap() {
                let reply = &data["transcript"]["responses"][i];
                i += 1;
                let Some(call) = handler(name) else { continue };
                methods.insert(name.to_owned());
                let key = format!("{} {i} {name}", entry.file_name().to_string_lossy());
                let result = match call(&model, &req["params"]) {
                    Ok(value) => json!({"ok":true,"result":value}),
                    Err(e) => json!({"ok":false,"error":e}),
                };
                actual.insert(key.clone(), result);
                expected.insert(
                    key,
                    if reply["ok"] == true {
                        json!({"ok":true,"result":reply["result"]})
                    } else {
                        json!({"ok":false,"error":reply["error"]})
                    },
                );
            }
        }
        assert_eq!(i, data["transcript"]["responses"].as_array().unwrap().len());
    }
    assert_eq!(methods.len(), 20);
    assert_eq!(before, snapshot(temp.path()));
    fs::write(
        temp.path().join("actual.json"),
        jsjson::stringify(&Value::Object(actual.into_iter().collect())).unwrap(),
    )
    .unwrap();
    let replies:Value=jsjson::parse_slice(&node(r#"
        import {Normalizer} from './scripts/broker-parity/normalize.ts';
        import {readFileSync} from 'node:fs';
        console.log(JSON.stringify(new Normalizer(process.argv[1]).value(JSON.parse(readFileSync(process.argv[1]+'/actual.json')))));
    "#,&[root])).unwrap();
    let mut failures = Vec::new();
    for (k, v) in &expected {
        if replies[k] != *v {
            let actual = jsjson::stringify(&replies[k]).unwrap();
            let expected = jsjson::stringify(v).unwrap();
            let offset = actual
                .bytes()
                .zip(expected.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            let sample = |s: &str| {
                s.chars()
                    .skip(offset.saturating_sub(80))
                    .take(250)
                    .collect::<String>()
            };
            failures.push(format!(
                "{k} differs at {offset}\nactual {}\nexpected {}",
                sample(&actual),
                sample(&expected)
            ));
        }
    }
    eprintln!(
        "{} methods, {} responses, {} differences",
        methods.len(),
        expected.len(),
        failures.len()
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

mod extra;

#[test]
#[ignore = "compares Zod diagnostics and defaults to installed TypeScript schemas"]
fn params_match_typescript() {
    let output = node(
        r#"
        import {AgentWorkerEventsParamsSchema as events} from './src/orchestration/worker-control-service.ts';
        import {AgentNotificationsReadParamsSchema as inbox} from './src/orchestration/orchestrator-notification-control.ts';
        import {AgentReadParamsSchema as read} from './src/orchestration/agent-control-service.ts';
        const actorSessionId = process.argv[1];
        const schemas = {'agent.worker.events':events,'agent.notifications.read':inbox,'agent.thread.read':read};
        const cases = [null, [], {}, false, {actorSessionId, sessionId:actorSessionId, strip:true},
            {actorSessionId:null, cursor:'1', kinds:{}, limit:0.1},
            {actorSessionId, waveId:'', kinds:[], acknowledgeHandoffIds:[actorSessionId,actorSessionId]},
            {actorSessionId, limit:9e20, cursor:-1, waveId:'雪'.repeat(257), severities:['bad']},
            {actorSessionId, attentionReceiptId:actorSessionId},
            {actorSessionId, attentionEpoch:actorSessionId, acknowledgeThrough:0},
            {actorSessionId, maxBytes:1023, sessionId:'x', continuation:{digest:'wrong',byteOffset:0}},
            {actorSessionId, kinds:['unknown',null], limit:0, view:'invalid'}];
        console.log(JSON.stringify(Object.entries(schemas).flatMap(([method,s])=>cases.map(input=>{
            const parsed=s.safeParse(input);
            return {method,input,...(parsed.success?{data:parsed.data}:{error:parsed.error.message})};
        }))));
    "#,
        &[ACTOR],
    );
    let cases = jsjson::parse_slice(&output).unwrap();
    for case in cases.as_array().unwrap() {
        let parsed = params::parse(case["method"].as_str().unwrap(), &case["input"]);
        if let Some(message) = case.get("error") {
            let error = parsed.unwrap_err();
            assert_eq!(error.code, "INVALID_REQUEST");
            assert_eq!(error.message, *message, "{case}");
        } else {
            assert_eq!(parsed.unwrap(), case["data"], "{case}");
        }
    }
}
