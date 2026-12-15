use super::*;
use std::io::Write;
use std::sync::mpsc::Receiver;
use std::time::Instant;

fn enqueue(service: &Service, name: &str, p: Value) -> Receiver<MethodResult> {
    let params = Document(params::parse(name, &p).unwrap());
    service.enqueue(name, Arc::new(params))
}

fn submitted(service: &Service, i: usize) -> Receiver<MethodResult> {
    enqueue(
        service,
        SUBMIT,
        json!({"workerId":WORKER, "eventId":format!("batch-{i}"),
        "kind":"PROGRESS", "summary":"Work continues"}),
    )
}

fn selections(service: &Service) -> usize {
    service
        .shared
        .publication
        .get()
        .unwrap()
        .selections
        .load(Ordering::Relaxed)
}

#[test]
fn queued_reports_share_verified_selection_but_every_transaction_syncs() {
    let (dir, service, _) = setup();
    let syncs = Arc::new(AtomicU64::default());
    let counter = syncs.clone();
    *service.shared.publication.get().unwrap().before_sync.lock() = Some(Box::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }));
    let queued: Vec<_> = (0..40).map(|i| submitted(&service, i)).collect();
    for (i, request) in queued.into_iter().enumerate() {
        let reply = service.resolve(request).unwrap();
        if i < 20 {
            assert_eq!(reply["code"], "accepted");
            assert_eq!(reply["sequence"], i + 1);
            if i != 0 {
                assert_eq!(reply["supersededEventIds"][0], format!("batch-{}", i - 1));
            }
        } else {
            assert_eq!(reply["errorCode"], "RATE_LIMITED");
        }
    }
    assert_eq!(selections(&service), 2);
    // One registration plus 40 accepted or rejected mutation receipts.
    assert_eq!(syncs.load(Ordering::SeqCst), 41);
    assert_eq!(service.shared.generation(Cache::Replay), 41);
    let replayed = store::WorkerCoordinationStore::new(dir.path())
        .replay_copy()
        .unwrap();
    assert_eq!(replayed.receipts.len(), 41);
    assert_eq!(replayed.events.len(), 20);
    assert_eq!(
        replayed
            .events
            .iter()
            .filter(|e| e["state"] == "active")
            .count(),
        1
    );
}

#[test]
fn failed_batch_stops_before_selecting_next_request_and_retries_barrier() {
    let (dir, service, _) = setup();
    let a = enqueue(&service, HANDOFF, first_handoff());
    let b = enqueue(&service, HANDOFF, first_handoff());
    let attempts = AtomicU64::default();
    *service.shared.publication.get().unwrap().before_sync.lock() = Some(Box::new(move || {
        if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(std::io::Error::from_raw_os_error(nix::libc::EIO).into());
        }
        Ok(())
    }));
    assert_eq!(service.resolve(a).unwrap_err().code, "EIO");
    assert_eq!(selections(&service), 1);
    assert!(service.local.lock().credentials.is_empty());
    assert_eq!(service.resolve(b).unwrap()["committed"], true);
    assert_eq!(selections(&service), 2);
    assert_eq!(
        fs::read_to_string(dir.path().join(LOG))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

// Deterministic broker time advances four seconds per call so all 100 writes
// are admitted, including during a batch. No change to the actual fsync path.
struct Benchmark(Arc<Fixture>);
impl Hooks for Benchmark {
    fn records(&self, pages: &Agents) -> Result<Vec<Arc<Value>>, RpcError> {
        let mut now = self.0.now.lock();
        *now = iso(millis(&now) + 4_000);
        self.0.records(pages)
    }
    fn now(&self) -> String {
        self.0.now()
    }
    fn id(&self) -> String {
        self.0.id()
    }
    fn token(&self) -> String {
        self.0.token()
    }
}

fn seed(path: &Path) {
    let sample = jsjson::parse_slice(EXPECTED.split(|&b| b == b'\n').nth(4).unwrap()).unwrap();
    let mut event = sample["events"][0].clone();
    event["state"] = "closed".into();
    event["receivedAt"] = "2020-01-01T00:00:00.000Z".into();
    let mut file = store::files::open_private_append_file(path).unwrap();
    // Irreducible receipts keep startup maintenance from compacting the seed.
    let payload = "r".repeat(640 * 1024);
    for chunk in 0..100 {
        let events: Vec<_> = (1..=100)
            .map(|i| {
                let n = chunk * 100 + i;
                event["eventId"] = format!("retained-{n}").into();
                event["sequence"] = n.into();
                event["ordinal"] = n.into();
                event.clone()
            })
            .collect();
        let row = json!({"schemaVersion":1,"recordType":"worker-coordination.transaction",
            "transactionId":format!("10000000-0000-4000-8000-{chunk:012}"),
            "persistedAt":sample["persistedAt"], "subjects":[], "events":events,
            "checkpoints":[], "audits":[], "liveness":[], "handoffs":[],
            "receipts":[{"mutationId":format!("retained-{chunk}"), "operation":"event-submit",
            "recordedAt":sample["persistedAt"],"result":payload}]});
        writeln!(file, "{}", jsjson::stringify(&row).unwrap()).unwrap();
    }
    store::files::sync_and_close(file).unwrap();
}

#[test]
#[ignore = "manual retained-journal write benchmark"]
fn sustained_writes_against_retained_history() {
    let seed_dir = tempfile::tempdir().unwrap();
    let source = seed_dir.path().join(LOG);
    seed(&source);
    let bytes = fs::metadata(&source).unwrap().len();
    assert!(bytes >= 64 * 1024 * 1024);
    let mut digest = None;
    for width in [1, 32] {
        let (dir, mut service, f) = setup();
        service.hooks = Box::new(Benchmark(f));
        let path = dir.path().join(LOG);
        fs::copy(&source, &path).unwrap();
        let warm = service.resolve(submitted(&service, 0)).unwrap();
        assert_eq!(warm["sequence"], 10_001);
        let start = Instant::now();
        for first in (1..=100).step_by(width) {
            let requests: Vec<_> = (first..(first + width).min(101))
                .map(|n| (n, submitted(&service, n)))
                .collect();
            for (n, request) in requests {
                let ack = service.resolve(request).unwrap();
                assert_eq!(ack["code"], "accepted");
                assert_eq!(ack["sequence"], 10_001 + n);
            }
        }
        let elapsed = start.elapsed();
        let count = selections(&service) - 1;
        assert_eq!(count, 100usize.div_ceil(width));
        let hash = hex::encode(Sha256::digest(fs::read(path).unwrap()));
        eprintln!(
            "retained={bytes} inactive=10000 writes=100 width={width} selections={count} elapsed={elapsed:?} sha256={hash}"
        );
        assert_eq!(digest.get_or_insert(hash.clone()), &hash);
    }
}
