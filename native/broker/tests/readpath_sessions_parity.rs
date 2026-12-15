//! Direct Phase 1 replay. Uses B2's actual TS seeds and substitutions, with
//! no broker process, sockets, provider state, or pre-existing HOME.
use cyberdeck_broker::{
    jsjson,
    methods::sessions::{METHODS, Model, handle},
    projection::{context::ReadContext, sessions::Sessions},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fingerprint(dir: &Path) -> Vec<(PathBuf, u32, i64, i64, Vec<u8>)> {
    let mut result = vec![];
    for e in fs::read_dir(dir).unwrap() {
        let path = e.unwrap().path();
        let m = fs::symlink_metadata(&path).unwrap();
        let hash = if m.is_dir() {
            result.extend(fingerprint(&path));
            vec![]
        } else {
            assert!(m.is_file());
            Sha256::digest(fs::read(&path).unwrap()).to_vec()
        };
        result.push((path, m.mode(), m.ctime(), m.ctime_nsec(), hash));
    }
    result.sort();
    result
}

fn node(dir: &Path, script: &str) -> Command {
    let mut cmd = Command::new("node");
    cmd.current_dir(repo())
        .env("HOME", dir)
        .env("TSX_DISABLE_CACHE", "1")
        .args(["--import", "tsx", "--input-type=module", "--eval", script]);
    cmd
}

fn seeds(dir: &Path) {
    let exit=node(dir,r#"
        import { withSeed } from './scripts/broker-parity/fixtures.ts'
        import { cp } from 'node:fs/promises'
        for (const seed of ['small','big','empty']) {
          await withSeed(seed, async ({state}) => cp(state, process.argv[1]+'/'+seed, {recursive:true}))
        }
    "#).arg(dir).status().unwrap();
    assert!(exit.success());
}

fn normalize(dir: &Path, input: Value) -> Value {
    let mut child=node(dir,r#"
        import { Normalizer } from './scripts/broker-parity/normalize.ts'
        import { readFileSync } from 'node:fs'
        const scenarios = JSON.parse(readFileSync(0,'utf8'))
        for (const k in scenarios) scenarios[k] = new Normalizer(process.argv[1]).value(scenarios[k])
        process.stdout.write(JSON.stringify(scenarios))
    "#).arg(dir).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(jsjson::stringify(&input).unwrap().as_bytes())
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success());
    jsjson::parse_slice(&result.stdout).unwrap()
}

// Avoid printing hundreds of kilobytes for one divergent record.
fn compare(path: &str, expected: &Value, actual: &Value) {
    if expected == actual {
        return;
    }
    match (expected, actual) {
        (Value::Array(a), Value::Array(b)) => {
            assert_eq!(a.len(), b.len(), "{path}");
            for (i, (a, b)) in a.iter().zip(b).enumerate() {
                compare(&format!("{path}/{i}"), a, b)
            }
        }
        (Value::Object(a), Value::Object(b)) => {
            assert_eq!(
                a.keys().collect::<BTreeSet<_>>(),
                b.keys().collect::<BTreeSet<_>>(),
                "{path}"
            );
            for (key, v) in a {
                compare(&format!("{path}/{key}"), v, &b[key])
            }
        }
        _ => assert_eq!(expected, actual, "{path}"),
    }
}

// Explicit opt-in because Rust-only jobs have neither Node nor the JS install.
#[test]
#[ignore = "requires the B2 JS fixture generator and Node with tsx"]
fn direct_b2_sessions() {
    let dir = tempfile::tempdir().unwrap();
    seeds(dir.path());
    let before = fingerprint(dir.path());
    let mut expected = json!({});
    let mut actual = json!({});
    let mut covered = BTreeSet::new();
    let mut status = 0;
    for name in ["empty", "errors", "sessions", "fleet", "local", "big-state"] {
        let path = repo().join(format!("test/fixtures/broker-parity/golden/{name}.json"));
        let oracle: Value = jsjson::parse_slice(&fs::read(path).unwrap()).unwrap();
        let scenario = &oracle["scenario"];
        let state_dir = dir.path().join(scenario["seed"].as_str().unwrap());
        let registry = Arc::new(Sessions::open(Arc::new(ReadContext { state_dir })).unwrap());
        let model = Model::new(registry.clone());
        let mut i = 0;
        let mut previous = Value::Null;
        let mut observed = vec![];
        let mut goldens = vec![];
        for request in scenario["requests"].as_array().unwrap() {
            let method = request["method"].as_str().unwrap();
            let mut params = request["params"].clone();
            if params["version"] == "$previous.version" {
                params["version"] = previous.clone()
            }
            for _ in 0..request["concurrency"].as_u64().unwrap() {
                let response = &oracle["transcript"]["responses"][i];
                i += 1;
                if method == "broker.status" {
                    // R1 owns the frame, ceiling, and PID. R3a supplies this callback.
                    assert_eq!(
                        registry.active_workers(),
                        response["result"]["workers"]["activeWorkers"]
                            .as_u64()
                            .unwrap()
                    );
                    status += 1;
                    continue;
                }
                if !METHODS.contains(&method) {
                    continue;
                }
                covered.insert(method.to_owned());
                let mut actual = json!({"id":i+1,"type":"response"});
                match handle(&model, method, &params) {
                    Ok(result) => {
                        previous = result["version"].clone();
                        actual["ok"] = true.into();
                        actual["result"] = result;
                    }
                    Err(error) => {
                        actual["ok"] = false.into();
                        actual["error"] = json!(error);
                    }
                }
                observed.push(actual);
                goldens.push(response.clone());
            }
        }
        assert!(
            oracle["transcript"]["pushes"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        actual[name] = Value::Array(observed);
        expected[name] = Value::Array(goldens);
    }
    assert_eq!(covered, METHODS.iter().map(|m| m.to_string()).collect());
    assert_eq!(status, 10);
    let normalized = normalize(dir.path(), actual);
    assert_eq!(
        before,
        fingerprint(dir.path()),
        "read methods touched input files"
    );
    compare("responses", &expected, &normalized);
}

#[test]
#[ignore = "requires Node with tsx and the TS Strigoi stores"]
fn retention_respects_resident_and_packet_sources_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let output = node(root, r#"
        import {ArtifactStore} from './src/persistence/artifact-store.ts';
        import {StrigoiPackets} from './src/persistence/strigoi-packets.ts';
        import {StrigoiStore} from './src/persistence/strigoi-store.ts';
        import {StrigoiSourceArchive} from './src/persistence/strigoi-source-archive.ts';
        import {retainEvidenceReferences} from './src/persistence/strigoi-evidence-deletion.ts';
        import {generate,resident,at,id} from './scripts/bench-state-fixtures.ts';
        import {readFile, writeFile} from 'node:fs/promises';
        const root = process.argv[1];
        await generate(root,{threads:6,snapshots:6,coordinationMiB:0,instructions:0,bindings:1});
        const catalog = root + '/sessions/catalog.jsonl';
        await writeFile(catalog, (await readFile(catalog, 'utf8')).replaceAll('"pinned":true','"pinned":false'));
        await writeFile(root+'/config.json',JSON.stringify({threadRetention:{maxAgeDays:null,maxThreads:1}}));
        const packets = new StrigoiPackets(new ArtifactStore(root));
        const sources = await packets.copy({kind:"turn",id:"turn",revision:"1"},"雪".repeat(29000),[id(2)]);
        const author = {sessionId:resident.sessionId,generation:1,incarnation:1};
        const latestPacket = await packets.write(author,'handoff',sources,at);
        await new StrigoiStore(root).compareAndSwap(0,'start',{schemaVersion:1,revision:1,desired:'enabled',
            selection:{provider:'codex',model:'test',cwd:resident.cwd},activeBinding:resident,
            activeGeneration:1,incarnation:1,retainedSessionIds:[resident.sessionId],latestPacket,updatedAt:at});
        await new StrigoiSourceArchive(root,packets).capture("turn","archive","archived turn",[id(3)]);
        await retainEvidenceReferences(root,[id(4)]);
        console.log(JSON.stringify({ids:[id(0),id(1),id(2),id(3),id(4),id(5)], hash:sources.at(-1).copy.sha256}));
    "#).arg(root).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Value = jsjson::parse_slice(&output.stdout).unwrap();
    let check = |count: usize| {
        let before = fingerprint(root);
        let registry = Sessions::open(Arc::new(ReadContext {
            state_dir: root.to_owned(),
        }))
        .unwrap();
        let recovered = registry.list().unwrap();
        let ids = recovered
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].clone())
            .collect::<Vec<_>>();
        assert_eq!(ids, &expected["ids"].as_array().unwrap()[..count]);
        assert_eq!(before, fingerprint(root));
    };
    // Count limit, resident, final packet source, incremental archive and evidence safety.
    check(5);
    let path = root
        .join("artifacts/sha256")
        .join(expected["hash"].as_str().unwrap());
    let mut broken = fs::read(&path).unwrap();
    broken[0] ^= 1;
    fs::write(&path, &broken).unwrap();
    check(6);
    broken[0] ^= 1;
    fs::write(path, broken).unwrap();
    check(5);
    let evidence = root.join("orchestration/strigoi");
    let archive = evidence.join("sources.jsonl");
    let bytes = fs::read(&archive).unwrap();
    fs::write(&archive, &bytes[..bytes.len() - 1]).unwrap();
    check(6);
    fs::write(archive, bytes).unwrap();
    check(5);
    fs::remove_file(evidence.join("evidence-safety.json")).unwrap();
    check(6);
}

// Exercise the actual inline schemas as well as the exported ones. The first
// access to broker state stops execution after successful TS validation.
#[test]
#[ignore = "compares Zod errors to the TS broker method modules"]
fn request_diagnostics_match_ts_handlers() {
    let dir = tempfile::tempdir().unwrap();
    let output = node(dir.path(), r#"
        import {sessionMethods} from './src/broker/server/session-methods.ts';
        import {fleetMethods} from './src/broker/server/fleet-methods.ts';
        import {activityMethods} from './src/broker/server/activity-methods.ts';
        import {ZodError} from 'zod';
        const methods = {...sessionMethods,...fleetMethods,...activityMethods};
        const stop = Symbol('validated');
        const server = new Proxy({}, {get(){throw stop}});
        const id = '00000000-0000-4000-8000-000000000001';
        const inputs = [null, [], false, '', 1, {}, {sessionId:id}, {runId:id}, {schemaVersion:1},
            {sessionId:'bad',limit:-2,afterCursor:-2,afterSequence:-1},
            {limit:0,version:3,includeTiming:1,detachIdentity:'  '},
            {limit:0.1,afterCursor:'x',afterSequence:{},sessionId:[],runId:1},
            {limit:9e20,afterCursor:-9e20,afterSequence:9e20,sessionId:id,runId:null},
            {schemaVersion:0,b:2,a:3,5:4,1:5}, {sessionId:id,limit:2001,afterCursor:0},
            {detachIdentity:'領'.repeat(201)}, {detachIdentity:'  key '},
            {version:'',includeTiming:true}];
        const rows = [];
        for (const name of ['session.snapshot','session.launchRecord','thread.read','thread.changes',
            'fleet.snapshot','fleet.reattach','activity.read','activity.readSession',
            'local.worker.v1.snapshot','local.worker.v1.subscribe','local.worker.v1.unsubscribe']) {
            for (const params of inputs) {
                try {await methods[name](server, {}, {params}); throw new Error(name)}
                catch (e) {
                    if (e !== stop && !(e instanceof ZodError)) throw e;
                    rows.push({name,params,error:e === stop ? null : e.message});
                }
            }
        }
        console.log(JSON.stringify(rows));
    "#).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cases = jsjson::parse_slice(&output.stdout).unwrap();
    assert_eq!(cases.as_array().unwrap().len(), 198);
    let model = Model::new(Arc::new(
        Sessions::open(Arc::new(ReadContext {
            state_dir: dir.path().to_owned(),
        }))
        .unwrap(),
    ));
    for case in cases.as_array().unwrap() {
        let result = handle(&model, case["name"].as_str().unwrap(), &case["params"]);
        let error = result.err().filter(|e| e.code == "INVALID_REQUEST");
        assert_eq!(
            error.map(|e| e.message),
            case["error"].as_str().map(String::from),
            "{case}"
        );
    }
}

#[test]
#[ignore = "compares local worker projections to the TS service and its budget schema"]
fn budgets_match_ts_for_terminal_workers() {
    let dir = tempfile::tempdir().unwrap();
    let output = node(dir.path(), r#"
        import {generate,at} from './scripts/bench-state-fixtures.ts';
        import {readFile, writeFile} from 'node:fs/promises';
        import {LocalWorkerControlService} from './src/orchestration/local-worker-control-service.ts';
        import {createWorkerBudgetRecord} from './src/domain/worker-budget.ts';
        const root = process.argv[1];
        await generate(root,{threads:6,snapshots:6,coordinationMiB:0,instructions:0,bindings:1});
        const read = async file => (await readFile(file,'utf8')).trim().split('\n').map(s=>JSON.parse(s));
        const records = (await read(root+'/sessions/catalog.jsonl')).map(row=>row.record);
        const file = root + '/orchestration/worker-coordination-v1.jsonl';
        const transactions = await read(file);
        const all = new Map();
        const observed = {status:'known',unit:'tokens',amount:83,source:'terminal-token-counter',
            quality:'exact',observedAt:at,staleAfterMs:1};
        for (const [i,row] of transactions.entries()) {
            const subject = row.subjects[0];
            const unit = ['wall-clock-ms','tokens','percent','tokens'][i];
            const budget = createWorkerBudgetRecord({resource:'session',allocation:{unit,amount:100}},at);
            if (i===0) {
                budget.measurement = {...observed,unit,amount:125,source:'wall-clock'};
                budget.enforcement = {state:'hard-stop-requested',revision:1,reachedAt:at,stopRequestedAt:at};
            }
            if (i===1 || i===2) budget.measurement = observed;
            if (i===1) {
                budget.providerRemaining = {status:'available',unit:'percent',amount:42,
                    quality:'approximate',observedAt:at,staleAfterMs:1};
                budget.enforcement = {state:'soft-notified',revision:1,reachedAt:at,notifiedAt:at};
            }
            all.set(subject.subjectId,budget);
            subject.budget = budget;
        }
        await writeFile(file,transactions.map(t=>JSON.stringify(t)+'\n').join(''));
        const service = new LocalWorkerControlService({
            registry:{list:()=>records,onSessionUpdate:()=>()=>{},
                workerTruth:()=>({state:'exited',terminal:true,detail:'Provider process exited cleanly'})},
            budgets:{onBudgetUpdate:()=>()=>{},getBudget:id=>all.get(id)},
        });
        console.log(JSON.stringify(service.snapshot()));
        service.close();
    "#).arg(dir.path()).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let before = fingerprint(dir.path());
    let expected: Value = jsjson::parse_slice(&output.stdout).unwrap();
    let sessions = Sessions::open(Arc::new(ReadContext {
        state_dir: dir.path().to_owned(),
    }))
    .unwrap();
    let result = sessions.local_snapshot(0).unwrap();
    // Reduce numeric spelling and the wall clock exactly as the wire oracle does.
    let pair = normalize(dir.path(), json!({"actual":result,"expected":expected}));
    compare("budget", &pair["expected"], &pair["actual"]);
    assert_eq!(before, fingerprint(dir.path()));
}
