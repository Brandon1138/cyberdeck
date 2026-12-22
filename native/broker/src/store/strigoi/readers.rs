//! One set of validated readers per canonical state root. Never hold a
//! reader mutex across capture, callbacks, or a resident authority acquire.
use super::super::{
    InstructionStore, SessionStore, ThreadTranscriptStore, WorkerCoordinationStore,
    lines::{Version, version},
};
use super::*;
use crate::projection::shared::Shared;

pub(super) struct Readers {
    pub coordination: WorkerCoordinationStore,
    pub instructions: Mutex<InstructionStore>,
    pub(super) sessions: Mutex<SessionStore>,
    transcript: Mutex<Option<(Stamp, ThreadTranscriptStore)>>,
    registry: Mutex<Weak<Shared>>,
    #[cfg(test)]
    pub durable_queries: std::sync::atomic::AtomicUsize,
}

// Transcript metadata is hydrated once. Even a same-length edit, removal,
// segment rotation or catalog generation change must replace that hydration.
type Stamp = [Option<Version>; 5];

// A session status update can append to the catalog as the terminal publishes
// its final frame. Discard the projection and revalidate both files together.
// Growth never certifies the old prefix. Fail closed on rotation, replacement,
// truncation, same-size edits or changes to a retained segment.
fn active_files_grew(before: &Stamp, after: &Stamp) -> bool {
    before != after
        && before[2..] == after[2..]
        && before[..2].iter().zip(&after[..2]).all(|(old, new)| {
            old == new
                || matches!((old, new), (Some(a), Some(b))
                    if a.dev == b.dev && a.ino == b.ino && a.size < b.size)
        })
}

fn stamp(root: &Path) -> Result<Stamp> {
    let dir = root.join("threads");
    Ok([
        version(&root.join("sessions/catalog.jsonl"))?,
        version(&dir.join("semantic-transcript.jsonl"))?,
        version(&dir.join("semantic-transcript.1.jsonl"))?,
        version(&dir.join("semantic-transcript.2.jsonl"))?,
        version(&dir.join("semantic-transcript.3.jsonl"))?,
    ])
}

impl Readers {
    pub fn new(root: &Path) -> Self {
        Self {
            coordination: WorkerCoordinationStore::new(root),
            instructions: Mutex::new(InstructionStore::new(root)),
            sessions: Mutex::new(SessionStore::new(root)),
            transcript: Mutex::default(),
            registry: Mutex::default(),
            #[cfg(test)]
            durable_queries: Default::default(),
        }
    }
}

impl StrigoiStore {
    pub(crate) fn attach_relevance(&self, shared: &Arc<Shared>) {
        *self.readers.registry.lock() = Arc::downgrade(shared);
    }

    pub(super) fn ownership(&self, ids: &[String], controller: &str, live: bool) -> Result<bool> {
        if live
            && let Some(shared) = self.readers.registry.lock().upgrade()
            && let Some(fence) = shared.publication.get()
            && let Some(answer) = fence.evidence_ownership(&shared, ids, controller)
        {
            return Ok(answer);
        }
        #[cfg(test)]
        self.readers
            .durable_queries
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.readers
            .coordination
            .has_evidence_ownership(&ids.iter().cloned().collect(), controller)
    }

    pub(super) fn sessions(&self) -> Result<Vec<Value>> {
        self.readers.sessions.lock().load()
    }

    /// Only side-effect-free reads of the projection belong in this callback.
    pub(super) fn transcript<T>(
        &self,
        read: impl Fn(&mut ThreadTranscriptStore) -> Result<T>,
    ) -> Result<T> {
        let mut cached = self.readers.transcript.lock();
        let mut before = stamp(&self.root)?;
        for _ in 0..3 {
            let mut reader = cached
                .take()
                .filter(|(old, _)| *old == before)
                .map(|(_, reader)| reader)
                .unwrap_or_else(|| ThreadTranscriptStore::new(&self.root));
            let result = read(&mut reader)?;
            let after = stamp(&self.root)?;
            if before == after {
                *cached = Some((before, reader));
                return Ok(result);
            }
            if !active_files_grew(&before, &after) {
                break;
            }
            before = after;
        }
        Err(StoreError::Changed(
            "Transcript changed during evidence read",
        ))
    }
}
