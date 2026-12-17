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

    pub(super) fn transcript<T>(
        &self,
        read: impl FnOnce(&mut ThreadTranscriptStore) -> Result<T>,
    ) -> Result<T> {
        let mut cached = self.readers.transcript.lock();
        let before = stamp(&self.root)?;
        let mut reader = cached
            .take()
            .filter(|(old, _)| *old == before)
            .map(|(_, reader)| reader)
            .unwrap_or_else(|| ThreadTranscriptStore::new(&self.root));
        let result = read(&mut reader)?;
        if stamp(&self.root)? != before {
            return Err(StoreError::Changed(
                "Transcript changed during evidence read",
            ));
        }
        *cached = Some((before, reader));
        Ok(result)
    }
}
