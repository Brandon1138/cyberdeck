//! Only pure v1 decoding leaves the connection thread. Hold the read
//! transaction throughout. Deliver in SQL sequence even on parser failure.
//! Every queued result owns a Document (stack-safe drop on cancellation).
use super::*;
use std::{borrow::Cow, sync::mpsc::sync_channel, thread};

pub(super) struct Envelope<'a> {
    pub seq: usize,
    pub id: Cow<'a, str>,
    pub line: Cow<'a, str>,
    pub chain: [u8; 32],
}

impl<'a> Envelope<'a> {
    fn read(row: &'a rusqlite::Row<'_>) -> Result<Self> {
        Ok(Self {
            seq: row.get(0)?,
            id: Cow::Borrowed(row.get_ref(1)?.as_str().map_err(|_| store::corrupt())?),
            line: Cow::Borrowed(
                std::str::from_utf8(row.get_ref(2)?.as_blob().map_err(|_| store::corrupt())?)
                    .map_err(|_| store::corrupt())?,
            ),
            chain: row.get(3)?,
        })
    }

    fn owned(self) -> Envelope<'static> {
        Envelope {
            seq: self.seq,
            id: Cow::Owned(self.id.into_owned()),
            line: Cow::Owned(self.line.into_owned()),
            chain: self.chain,
        }
    }

    fn decode(&self, path: &Path) -> Result<Document> {
        require(!self.line.contains('\n'))?;
        Log::Coordination(path).parse_record(&self.line, self.seq)
    }
}

const BATCH_BYTES: usize = 32 * 1024;
const BATCH_ROWS: usize = 32;

pub(super) fn scan(
    path: &Path,
    rows: rusqlite::Rows<'_>,
    len: usize,
    visit: impl FnMut(Envelope, Document) -> Result<()>,
) -> Result<()> {
    let workers = if len < 4096 {
        0
    } else {
        thread::available_parallelism()
            .map_or(0, |n| n.get().saturating_sub(1))
            .min(3)
    };
    scan_with_workers(path, rows, workers, visit)
}

fn scan_with_workers(
    path: &Path,
    mut rows: rusqlite::Rows<'_>,
    workers: usize,
    mut visit: impl FnMut(Envelope, Document) -> Result<()>,
) -> Result<()> {
    thread::scope(|scope| {
        let mut readers = Vec::new();
        for _ in 0..workers {
            let (send, input) = sync_channel::<Vec<Envelope<'static>>>(1);
            let (output, receive) = sync_channel(1);
            if thread::Builder::new()
                .spawn_scoped(scope, move || {
                    for batch in input {
                        let result: Vec<_> = batch
                            .into_iter()
                            .map(|e| {
                                let parsed = e.decode(path);
                                (e, parsed)
                            })
                            .collect();
                        if output.send(result).is_err() {
                            break;
                        }
                    }
                })
                .is_err()
            {
                // Resource pressure can reduce concurrency, never validation.
                break;
            }
            readers.push((send, receive));
        }
        let workers = readers.len();
        let stopped = || StoreError::Invalid("Coordination decoder stopped");
        let mut issued: usize = 0;
        let mut consumed: usize = 0;
        let mut drain =
            |until, visit: &mut dyn FnMut(Envelope, Document) -> Result<()>| -> Result<()> {
                while consumed < until {
                    let batch = readers[consumed % workers]
                        .1
                        .recv()
                        .map_err(|_| stopped())?;
                    for (e, result) in batch {
                        visit(e, result?)?;
                    }
                    consumed += 1;
                }
                Ok(())
            };
        let mut batch = Vec::new();
        let mut bytes = 0;
        loop {
            let read = rows
                .next()
                .map_err(StoreError::from)
                .and_then(|row| row.map(Envelope::read).transpose());
            let size = read
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
                .map(|e| e.line.len() + e.id.len());
            let inline = workers == 0 || size.is_none_or(|n| n > BATCH_BYTES);
            if !batch.is_empty()
                && (inline || bytes + size.unwrap_or(0) > BATCH_BYTES || batch.len() >= BATCH_ROWS)
            {
                // One outstanding batch per worker. A worker never waits for
                // a second result slot if the visitor fails or unwinds.
                drain((issued + 1).saturating_sub(workers), &mut visit)?;
                readers[issued % workers]
                    .0
                    .send(std::mem::take(&mut batch))
                    .map_err(|_| stopped())?;
                issued += 1;
                bytes = 0;
            }
            if inline {
                // Drain earlier rows before a read/conversion error or an
                // oversized line. Decode large envelopes directly from SQL.
                drain(issued, &mut visit)?;
            }
            let Some(e) = read? else { return Ok(()) };
            if inline {
                let parsed = e.decode(path)?;
                visit(e, parsed)?;
            } else {
                bytes += e.line.len() + e.id.len();
                batch.push(e.owned());
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_and_oversize_keep_the_first_diagnostic_in_file_order() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE t(seq INTEGER PRIMARY KEY, line BLOB)")?;
        let path = Path::new("fixture");
        for n in 1..=140 {
            let mut body = serde_json::json!({
                "schemaVersion":1,"recordType":"worker-coordination.transaction",
                "transactionId":format!("10000000-0000-4000-8000-{n:012}"),
                "persistedAt":"2026-12-15T00:00:00.000Z"
            });
            if n == 66 {
                body["receipts"] = serde_json::json!([{"mutationId":"m","operation":"register",
                    "recordedAt":"2026-12-15T00:00:00.000Z","result":"x".repeat(90_000)}]);
            }
            db.execute(
                "INSERT INTO t VALUES(?,?)",
                params![n, body.to_string().as_bytes()],
            )?;
        }
        let mut stmt = db.prepare("SELECT seq, 'id', line, zeroblob(32) FROM t ORDER BY seq")?;
        for workers in [0, 1, 3] {
            let mut count = 0;
            scan_with_workers(path, stmt.query([])?, workers, |e, row| {
                count += 1;
                assert_eq!(count, e.seq);
                if count == 66 {
                    assert!(matches!(e.line, Cow::Borrowed(_)));
                    assert_eq!(row["receipts"][0]["result"].as_str().unwrap().len(), 90_000);
                }
                Ok(())
            })?;
            assert_eq!(count, 140);
            let failed = scan_with_workers(path, stmt.query([])?, workers, |_, _| {
                Err(StoreError::Invalid("cancel"))
            });
            assert!(matches!(failed, Err(StoreError::Invalid("cancel"))));
        }
        db.execute_batch(
            "UPDATE t SET line=x'7b' WHERE seq=32; UPDATE t SET line=x'ff' WHERE seq=33",
        )?;
        for workers in [0, 1, 3] {
            let failure =
                scan_with_workers(path, stmt.query([])?, workers, |_, _| Ok(())).unwrap_err();
            assert_eq!(failure.line(), Some(32));
        }
        Ok(())
    }
}
