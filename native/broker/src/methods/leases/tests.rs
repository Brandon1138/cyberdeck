mod atomic;
mod batches;
mod projection;
mod publication;
mod socket;
mod sqlite;
use super::*;
use crate::projection::shared::Cache;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::atomic::{AtomicU64, Ordering};
use tempfile::TempDir;

const EXPECTED: &[u8] = include_bytes!("../../../tests/oracles/p2-coord/journal.jsonl");
const BINDINGS: &[u8] = include_bytes!("../../../tests/oracles/p2-coord/bindings.jsonl");
const LOG: &str = "orchestration/worker-coordination-v1.jsonl";
const ACTOR: &str = "11111111-1111-4111-8111-111111111111";
const PEER: &str = "22222222-2222-4222-8222-222222222222";
const WORKER: &str = "33333333-3333-4333-8333-333333333333";
const MANUAL: &str = "44444444-4444-4444-8444-444444444444";

fn cases() -> Value {
    jsjson::parse(include_str!("../../../tests/oracles/p2-coord/cases.json")).unwrap()
}

struct Fixture {
    now: Mutex<String>,
    sessions: Mutex<Vec<Arc<Value>>>,
    ids: AtomicU64,
    tokens: AtomicU64,
}
impl Hooks for Arc<Fixture> {
    fn now(&self) -> String {
        self.now.lock().clone()
    }
    fn records(&self, _: &Agents) -> Result<Vec<Arc<Value>>, RpcError> {
        Ok(self.sessions.lock().clone())
    }
    fn id(&self) -> String {
        format!(
            "00000000-0000-4000-8000-{:012}",
            self.ids.fetch_add(1, Ordering::Relaxed) + 1
        )
    }
    fn token(&self) -> String {
        format!(
            "oracle-token-{:032}",
            self.tokens.fetch_add(1, Ordering::Relaxed) + 1
        )
    }
}

fn setup() -> (TempDir, Service, Arc<Fixture>) {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("orchestration");
    fs::create_dir(&folder).unwrap();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
    let binding = folder.join("bindings.jsonl");
    fs::write(&binding, BINDINGS).unwrap();
    fs::set_permissions(binding, fs::Permissions::from_mode(0o600)).unwrap();
    let data = cases();
    let fixture = Arc::new(Fixture {
        now: Mutex::new(text(&data["now"]).to_owned()),
        sessions: Mutex::new(
            array(&data["sessions"])
                .iter()
                .cloned()
                .map(Arc::new)
                .collect(),
        ),
        ids: AtomicU64::default(),
        tokens: AtomicU64::default(),
    });
    // The writable broker is older than disconnect grace when either the
    // initial page or the ACK page is read. No synthetic disconnect is due.
    let mut shared = Shared::new(Arc::new(ReadContext {
        state_dir: dir.path().into(),
    }));
    Arc::get_mut(&mut shared).unwrap().started = millis(text(&data["now"])) - 20_000;
    let mut service = Service::new(shared);
    service.hooks = Box::new(fixture.clone());
    (dir, service, fixture)
}

fn tree(root: &Path) -> Value {
    let mut items = vec![];
    let mut paths = vec![root.join("orchestration")];
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    paths.extend(fs::read_dir(&paths[0]).unwrap().map(|r| r.unwrap().path()));
    paths.sort();
    for path in paths {
        let info = path.symlink_metadata().unwrap();
        let mut item = json!({"path":path.strip_prefix(root).unwrap().to_str().unwrap(),"mode":info.mode()&0o777});
        if info.is_file() {
            item["bytes"] = info.len().into();
        }
        items.push(item);
    }
    Value::Array(items)
}

fn call(service: &Service, method: &str, raw: &Value) -> MethodResult {
    let p = Document(params::parse(method, raw)?);
    service.request(method, p)
}

fn run_step(service: &Service, fixture: &Arc<Fixture>, step: &Value) -> MethodResult {
    if let Some(rename) = step.get("rename") {
        let mut records = fixture.sessions.lock();
        let r = records
            .iter_mut()
            .find(|r| r["id"] == rename["id"])
            .unwrap();
        Arc::make_mut(r)["name"] = rename["name"].clone();
    }
    let method = text(&step["method"]);
    let p = &step["params"];
    if let Some(at) = step["at"].as_str() {
        *fixture.now.lock() = at.to_owned();
    }
    if method == "expire" {
        return service.run(vec![], |cx| {
            cx.expire(text(&p["mutationId"]), text(&p["reason"]))
        });
    }
    if method == "liveness" {
        let id = text(&p["sessionId"]);
        let records = if p["state"] == "connected" {
            fixture.sessions.lock().clone()
        } else {
            vec![]
        };
        return service.run(records, |cx| {
            let c = controller(&cx.require_binding(id)?);
            cx.observe_session(&c, id, false, false)?;
            Ok(Value::Null)
        });
    }
    if method == "migration" {
        let records: Vec<_> = array(&p["sessionIds"])
            .iter()
            .map(|id| {
                fixture
                    .sessions
                    .lock()
                    .iter()
                    .find(|r| &r["id"] == id)
                    .unwrap()
                    .as_ref()
                    .clone()
            })
            .collect();
        return service.run(Vec::new(), |cx| registration::migrate(cx, &records));
    }
    let mut got = call(service, method, p)?;
    // The oracle calls WorkerControlService directly. BrokerServer adds the
    // execution hook only when the renewal actually ran.
    if method == LEASE && p["action"] == "renew" && got["idempotentReplay"] == false {
        assert_eq!(
            got["executionRenewals"],
            json!([{"workerId":WORKER,"status":"not-running"}])
        );
        remove(&mut got, "executionRenewals");
    }
    Ok(got)
}

fn prefix(lines: usize) -> &'static [u8] {
    let len: usize = EXPECTED
        .split_inclusive(|&b| b == b'\n')
        .take(lines)
        .map(<[u8]>::len)
        .sum();
    &EXPECTED[..len]
}

#[test]
fn typescript_service_results_journal_and_private_tree() {
    let (dir, service, fixture) = setup();
    let data = cases();
    for (index, step) in array(&data["steps"]).iter().enumerate() {
        let method = text(&step["method"]);
        let got = run_step(&service, &fixture, step)
            .unwrap_or_else(|e| panic!("step {index} {method}: {e:?}"));
        let lines = num(&step["lines"]) as usize;
        assert_eq!(
            jsjson::stringify(&got).unwrap(),
            jsjson::stringify(&step["result"]).unwrap(),
            "step {index} {method}"
        );
        let bytes = fs::read(dir.path().join(LOG)).unwrap();
        let expected = prefix(lines);
        if bytes != expected {
            let at = bytes
                .iter()
                .zip(expected)
                .position(|(a, b)| a != b)
                .unwrap_or(bytes.len().min(expected.len()));
            let snippet = |s: &[u8]| {
                String::from_utf8_lossy(&s[at.saturating_sub(100)..s.len().min(at + 160)])
                    .into_owned()
            };
            panic!(
                "step {index} {method}, byte {at}, Rust {} vs TS {}",
                snippet(&bytes),
                snippet(expected)
            );
        }
        assert_eq!(service.shared.generation(Cache::Replay), lines as u64);
    }
    assert_eq!(tree(dir.path()), data["tree"]);
    assert_eq!(
        fs::read(dir.path().join("orchestration/bindings.jsonl")).unwrap(),
        BINDINGS
    );
    assert_eq!(fs::read(dir.path().join(LOG)).unwrap(), EXPECTED);
}

#[test]
fn wire_diagnostics_match_zod() {
    let invalid = jsjson::document(include_str!(
        "../../../tests/oracles/p2-coord/validation.json"
    ))
    .unwrap();
    for (i, row) in array(&invalid).iter().enumerate() {
        let got = params::parse(text(&row["method"]), &row["params"]).unwrap_err();
        assert_eq!(got.code, "INVALID_REQUEST");
        assert_eq!(
            got.message,
            text(&row["error"]),
            "case {i} {}",
            row["method"]
        );
    }
}

fn first_handoff() -> Value {
    cases()["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["method"] == HANDOFF && v["result"]["committed"] == true)
        .unwrap()["params"]
        .clone()
}

#[test]
fn handoff_fences_prior_authority_and_survives_restart() {
    let (dir, service, fixture) = setup();
    let request = first_handoff();
    let record = call(&service, HANDOFF, &request).unwrap();
    let path = dir.path().join(LOG);
    let bytes = fs::read(&path).unwrap();
    assert_eq!(bytes.iter().filter(|&&b| b == b'\n').count(), 1);
    let row = jsjson::parse_slice(&bytes).unwrap();
    assert_eq!(array(&row["subjects"]).len(), 2);
    assert!(
        array(&row["subjects"])
            .iter()
            .all(|s| s["lease"]["version"] == 2)
    );
    let mut changed = request;
    changed["directive"] = "a different directive".into();
    assert_eq!(
        call(&service, HANDOFF, &changed).unwrap_err().code,
        "MUTATION_ID_COLLISION"
    );
    let ack = json!({"actorSessionId":ACTOR,"acknowledgeHandoffIds":[record["handoffId"]]});
    assert_eq!(
        call(&service, EVENTS, &ack).unwrap_err().code,
        "HANDOFF_NOT_FOUND"
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
    drop(service);
    let mut reopened = Service::startup(dir.path());
    reopened.hooks = Box::new(fixture.clone());
    let renew = json!({"actorSessionId":PEER,"scope":"worker","workerId":WORKER,"action":"renew","reason":"probe"});
    assert_eq!(
        call(&reopened, LEASE, &renew).unwrap()["results"][0]["code"],
        "OWNERSHIP_LOST"
    );
    let poll = json!({"actorSessionId":PEER});
    assert_eq!(
        call(&reopened, EVENTS, &poll).unwrap()["handoffs"][0]["handoffId"],
        record["handoffId"]
    );
    let ack = json!({"actorSessionId":PEER,"acknowledgeHandoffIds":[record["handoffId"]]});
    call(&reopened, EVENTS, &ack).unwrap();
    drop(reopened);
    let again = Service::startup(dir.path());
    assert!(
        call(&again, EVENTS, &poll)
            .unwrap()
            .get("handoffs")
            .is_none()
    );
    let after = fs::read(&path).unwrap();
    call(&again, EVENTS, &ack).unwrap();
    assert_eq!(fs::read(&path).unwrap(), after);
}

#[test]
fn transfer_rotates_both_tokens_and_holds_immutable_origins() {
    let (dir, service, _) = setup();
    let mut input = first_handoff();
    input["recipientSessionId"] = ACTOR.into();
    input["mutationId"] = "first".into();
    call(&service, HANDOFF, &input).unwrap();
    call(&service, HANDOFF, &first_handoff()).unwrap();
    let log = fs::read_to_string(dir.path().join(LOG)).unwrap();
    let rows: Vec<_> = log.lines().map(|s| jsjson::parse(s).unwrap()).collect();
    for (i, id) in [WORKER, MANUAL].into_iter().enumerate() {
        let old = &rows[0]["subjects"][i];
        let new = &rows[1]["subjects"][i];
        assert_eq!(new["origin"], old["origin"]);
        assert_eq!(new["lease"]["leaseId"], old["lease"]["leaseId"]);
        assert_ne!(new["lease"]["tokenHash"], old["lease"]["tokenHash"]);
        assert_eq!(new["lease"]["version"], 3);
        let release = json!({"actorSessionId":ACTOR,"scope":"worker","workerId":id,"action":"release","reason":"stale"});
        assert_eq!(
            call(&service, LEASE, &release).unwrap()["results"][0]["code"],
            "OWNERSHIP_LOST"
        );
    }
    assert_eq!(fs::read_to_string(dir.path().join(LOG)).unwrap(), log);
}

#[test]
fn explicit_expiry_is_atomic_and_idempotent() {
    let (dir, service, f) = setup();
    call(&service, HANDOFF, &first_handoff()).unwrap();
    *f.now.lock() = "2026-12-15T00:00:30.000Z".into();
    let expire = || service.run(vec![], |cx| cx.expire("expiry-test", "late"));
    assert_eq!(expire().unwrap()["outcomes"][1]["code"], "ORPHANED");
    assert_eq!(expire().unwrap()["idempotentReplay"], true);
    let state = store::WorkerCoordinationStore::new(dir.path())
        .replay_copy()
        .unwrap();
    assert_eq!(state.audits.len(), 6);
    assert_eq!(state.audits[2]["newLeaseState"], "expired");
    assert_eq!(state.audits[3]["newLeaseState"], "orphaned");
    assert!(
        state
            .subjects
            .iter()
            .all(|s| s["lease"].get("tokenHash").is_none())
    );
}

#[test]
fn session_observation_uses_fixed_grace_and_never_resurrects_expired_tokens() {
    let (dir, service, fixture) = setup();
    call(&service, HANDOFF, &first_handoff()).unwrap();
    let root = dir.path();
    // The managed observation supersedes a moving client heartbeat.
    let mut records = fixture
        .sessions
        .lock()
        .iter()
        .map(|r| r.as_ref().clone())
        .collect::<Vec<_>>();
    run_startup_liveness(root, &records).unwrap();
    *fixture.now.lock() = "2029-01-01T00:00:00.000Z".into();
    let held = service
        .run(vec![], |cx| Ok(cx.subject(WORKER).unwrap()))
        .unwrap();
    assert_eq!(held["lease"]["expiresAt"], "2029-01-01T00:00:30.000Z");
    records[1]["exitCode"] = 1.into();
    run_startup_liveness(root, &records).unwrap();
    let earlier = store::WorkerCoordinationStore::new(root)
        .replay_copy()
        .unwrap();
    let obs = earlier
        .liveness
        .iter()
        .find(|r| r["session"]["sessionId"] == PEER)
        .unwrap();
    let grace = millis(text(&obs["observedAt"])) + 15_000;
    *fixture.now.lock() = iso(grace - 1);
    let renew = json!({"actorSessionId":PEER,"scope":"worker","workerId":WORKER,"action":"renew","reason":"probe","mutationId":"during"});
    assert_eq!(
        call(&service, LEASE, &renew).unwrap()["results"][0]["code"],
        "ALREADY_CONTROLLED"
    );
    *fixture.now.lock() = iso(grace);
    let mut later = renew;
    later["mutationId"] = "deadline".into();
    let r = call(&service, LEASE, &later).unwrap();
    assert_eq!(r["results"][0]["code"], "ORPHANED");
    assert_eq!(r["results"][0]["leaseExpiresAt"], iso(grace));
    let state = store::WorkerCoordinationStore::new(root)
        .replay_copy()
        .unwrap();
    assert_eq!(
        state
            .liveness
            .iter()
            .find(|r| r["session"]["sessionId"] == PEER)
            .unwrap(),
        obs
    );
}

#[test]
fn no_custody_is_published_for_an_invalid_handoff_envelope() {
    let (dir, service, f) = setup();
    let mut sessions = f.sessions.lock();
    let manual = sessions.iter_mut().find(|s| s["id"] == MANUAL).unwrap();
    Arc::make_mut(manual)["name"] = "x".repeat(257).into();
    drop(sessions);
    let failure = call(&service, HANDOFF, &first_handoff()).unwrap_err();
    assert_eq!(failure.code, "INVALID_REQUEST");
    assert!(!dir.path().join(LOG).exists());
    assert_eq!(service.shared.generation(Cache::Replay), 0);
    assert!(service.local.lock().credentials.is_empty());
}

mod renewals;

#[tokio::test]
async fn handoff_and_replay_invalidate_an_idle_second_connection_once_each() {
    use crate::{
        protocol::{ClientFrame, RequestFrame, ServerFrame},
        server::Connection,
    };
    use tokio::time::{Duration, sleep, timeout};
    let (dir, service, _) = setup();
    let mut registry = MethodRegistry::broker(None, || 0);
    crate::methods::sessions::register(
        &mut registry,
        Arc::new(ReadContext {
            state_dir: dir.path().into(),
        }),
    );
    install(&mut registry, Arc::new(service));
    let (watch, mut pushes) = Connection::new();
    let (writer, _replies) = Connection::new();
    let frame = |name: &str, params: Value| {
        ClientFrame::Request(RequestFrame {
            id: 1,
            method: name.into(),
            params: RawValue::from_string(jsjson::stringify(&params).unwrap()).unwrap(),
        })
    };
    let reply = registry
        .dispatch(&watch, frame("fleet.subscribe", json!({})))
        .await;
    assert!(matches!(
        reply,
        ServerFrame::Response { outcome: Ok(_), .. }
    ));
    let mut committed = None;
    for _ in 0..2 {
        let reply = registry
            .dispatch(&writer, frame(HANDOFF, first_handoff()))
            .await;
        let ServerFrame::Response {
            outcome: Ok(result),
            ..
        } = reply
        else {
            panic!("expected successful handoff: {reply:?}");
        };
        assert_eq!(result["committed"], true);
        let bytes = fs::read(dir.path().join(LOG)).unwrap();
        if let Some(first) = committed.replace(bytes.clone()) {
            assert_eq!(bytes, first, "replay repeated the handoff");
        }
        assert_eq!(
            timeout(Duration::from_secs(3), pushes.recv())
                .await
                .unwrap(),
            Some(ServerFrame::FleetInvalidated)
        );
        sleep(Duration::from_millis(130)).await;
        assert!(pushes.try_recv().is_err());
    }
}
