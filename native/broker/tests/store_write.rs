//! The reverse interop test always emits an independent temporary tree.
//! Set R2_UPDATE_RUST_FIXTURES=1 to replace the checked-in copies too.
use cyberdeck_broker::store::{files::write_atomic_private_file, *};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

const WORKER: &str = "10000000-0000-4000-8000-000000000001";
const ACTOR: &str = "10000000-0000-4000-8000-000000000002";
const AT: &str = "2026-12-15T01:02:03.456Z";

struct Count;
impl JournalFold for Count {
    type State = usize;
    fn fold(&self, n: &mut usize, line: &str, _: usize) -> Result<()> {
        serde_json::from_str::<Value>(line)?;
        *n += 1;
        Ok(())
    }
}
fn emit(root: &Path) -> Result<()> {
    let id = |n| format!("20000000-0000-4000-8000-{n:012}");
    let append = |name: &str, row: Value| -> Result<()> {
        let mut log = ValidatedJournal::new(root.join(name), Count);
        let (before, snapshot) = log.read_snapshot(|v| *v)?;
        log.append(&row, Some(&snapshot))?;
        assert_eq!(log.read()?, before + 1);
        Ok(())
    };
    Journal::new(root).append(
        &json!({"data":{"test":true,"text":"π\n🦀","tiny":1e-7,"large":1e21},
        "occurredAt":AT,"type":"session.created","sessionId":WORKER,"id":id(1),"strip":true}),
    )?;
    let prompt = json!("Check ‘α’ and 🦀.\nDo not publish.");
    let mut snapshot = json!({"provider":"codex","cwd":"/work","detached":true,"sandbox":"read-only","executor":"host",
        "providerInstructions":prompt,"id":WORKER,"createdAt":AT,"updatedAt":AT,"executionState":"active",
        "attachmentState":"detached","pid":77,"exitCode":null,"childIds":[]});
    for n in [2, 3] {
        append(
            "sessions/catalog.jsonl",
            json!({"schemaVersion":2,"recordType":"session.snapshot","eventId":id(n),
            "persistedAt":AT,"snapshot":snapshot}),
        )?;
        snapshot["providerInstructions"] =
            json!({"sha256":hex::encode(Sha256::digest(stringify(&prompt)?))});
        snapshot["latestPreview"] = "done".into();
    }
    let instruction = json!({"id":id(4),"actorSessionId":ACTOR,"targetSessionId":WORKER,"message":"Review",
        "status":"completed","createdAt":AT,"updatedAt":AT,"expectedTurn":1,"messageId":id(5),"hop":0});
    append("orchestration/instructions.jsonl", instruction)?;
    let turn = json!({"id":id(6),"cursor":1,"sessionId":WORKER,"occurredAt":AT,"kind":"turn","source":"provider","text":"done",
        "data":{"turnNumber":1,"semanticTurnId":"codex:t1","transport":"provider-native","providerOccurredAt":AT}});
    append("threads/semantic-transcript.jsonl", turn.clone())?;
    write_atomic_private_file(
        &root.join(format!("threads/turn-ledgers/{WORKER}.json")),
        stringify(&json!({
            "sessionId":WORKER,"completedTurns":1,"canonicalTurns":1,"providerOccurredThrough":AT,"turns":[turn],
            "lastNativeTurn":turn,"instructionTargets":[{"instructionId":id(4),"expectedTurn":1,"renderedAt":AT}]
        }))?,
    )?;
    FleetDetachStore::new(root).append(
        &json!({"sessionId":WORKER,"identity":"operator","persistedAt":AT,
        "eventId":id(7),"recordType":"fleet.detach"}),
    )?;
    append(
        "ui/fleet-preferences.jsonl",
        json!({"recordType":"fleet.project","eventId":id(8),"persistedAt":AT,
        "root":"/work","registered":true}),
    )?;
    LeaseStore::new(root).append(&json!({"recordType":"lease.snapshot","eventId":id(9),"persistedAt":AT,"state":{
        "lease":{"leaseId":id(10),"repositoryPath":"/work","worktreePath":"/tree","holderSessionId":WORKER,
          "state":"held","acquiredAt":AT},"access":"read-only","canonicalRepositoryPath":"/work",
        "canonicalWorktreePath":"/tree","canonicalKey":"work:tree","fencingToken":2,"ownerKey":"test","lastRenewedAt":AT
    }}))?;
    append(
        "orchestration/worker-coordination-v1.jsonl",
        json!({"schemaVersion":1,"recordType":"worker-coordination.transaction",
        "transactionId":id(11),"persistedAt":AT,"receipts":[{"mutationId":"sample","operation":"renew","recordedAt":AT,"result":{"ok":true}}]}),
    )?;
    append(
        "orchestration/orchestrator-notifications-v1.jsonl",
        json!({"schemaVersion":1,"recordId":id(12),"persistedAt":AT,
        "recordType":"orchestrator-notification.append","notification":{"id":id(13),"cursor":1,"controllerId":"inbox",
        "kind":"progress","severity":"info","sessionId":WORKER,"summary":"done","refs":[],"wakeEligible":false,
        "createdAt":AT,"deliveredVia":[],"schemaVersion":1}}),
    )?;
    append(
        "orchestration/bindings.jsonl",
        json!({"key":"fleet","kind":"primary","sessionId":ACTOR,"provider":"codex",
        "cwd":"/work","sandbox":"read-only","scope":{"kind":"fleet"},"grant":{"subjectSessionId":ACTOR,
        "capabilities":["thread.read"],"scope":{"kind":"fleet"}},"createdAt":AT,"updatedAt":AT}),
    )?;
    append(
        "activity/activity.jsonl",
        json!({"schemaVersion":1,"eventId":id(14),"sequence":1,"sourceKey":"turn:t1",
        "runId":id(15),"workerId":WORKER,"sessionId":WORKER,"observedAt":AT,"kind":"provider.turn","provenance":"provider-native",
        "coverage":"complete-for-source","operation":"agent","outcome":"observed"}),
    )?;
    Ok(())
}
fn compare(dir: &Path, stored: &Path, update: bool) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = stored.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            compare(&entry.path(), &path, update)?;
        } else {
            let bytes = fs::read(entry.path())?;
            if update {
                fs::create_dir_all(stored)?;
                fs::write(&path, &bytes)?;
            }
            assert_eq!(bytes, fs::read(&path)?, "{}", path.display());
        }
    }
    Ok(())
}
#[test]
fn rust_tree_is_reproducible() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    emit(tmp.path())?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/store/rust");
    compare(
        tmp.path(),
        &root,
        std::env::var("R2_UPDATE_RUST_FIXTURES").as_deref() == Ok("1"),
    )
}
