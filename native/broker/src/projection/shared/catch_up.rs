//! A bounded suffix of already validated, durably committed SQL envelopes.
//! Losing it costs a full replay. It never establishes authority or repairs a gap.
use super::*;

const MAX_ROWS: usize = 64;
const MAX_BYTES: usize = 1024 * 1024;

#[derive(Default)]
pub(super) struct Suffix {
    start: u64,
    bytes: usize,
    rows: Vec<(Box<str>, [u8; 32])>,
}

// Include the generation so even a transposed pair cannot be folded.
fn fingerprint(previous: u64, raw: &str) -> [u8; 32] {
    Sha256::new()
        .chain_update(previous.to_be_bytes())
        .chain_update(raw)
        .finalize()
        .into()
}

impl Suffix {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    fn ends_at(&self, generation: u64) -> bool {
        self.start.checked_add(self.rows.len() as u64) == Some(generation)
    }

    fn push(&mut self, previous: u64, raw: &str) {
        if self.rows.is_empty() {
            self.start = previous;
        }
        if !self.ends_at(previous)
            || self.rows.len() >= MAX_ROWS
            || raw.len() > MAX_BYTES - self.bytes
        {
            self.clear();
            return;
        }
        self.bytes += raw.len();
        self.rows.push((raw.into(), fingerprint(previous, raw)));
    }
}

impl Shared {
    // Writer holds pending and SQL. A reader holding replay may need SQL
    // for a cache check, so never wait for replay. The suffix mutex is last.
    pub(crate) fn sql_replay_commit(&self, row: &Value, raw: &str) {
        let previous = self.generations[Cache::Replay as usize].fetch_add(1, Ordering::AcqRel);
        if let Some(mut slot) = self.replay.try_lock()
            && let Some(cache) = slot.as_mut()
            && cache.generation == previous
            && let Some(history) = Arc::get_mut(&mut cache.history)
        {
            if history.get_mut().fold(row).is_ok() {
                cache.generation = previous.wrapping_add(1);
            } else {
                *slot = None;
            }
            return;
        }
        self.deferred.lock().push(previous, raw);
    }

    // Caller holds pending (after publication.reader) and replay. Discard
    // the entire scratch projection on any gap, pin or partial fold.
    pub(super) fn catch_up(&self, cache: &mut Option<Replay>, generation: u64) -> bool {
        let suffix = std::mem::take(&mut *self.deferred.lock());
        if suffix.rows.is_empty() {
            return false;
        }
        let Some(mut prior) = cache.take() else {
            return false;
        };
        if prior.generation != suffix.start || !suffix.ends_at(generation) {
            return false;
        }
        let Some(history) = Arc::get_mut(&mut prior.history) else {
            return false;
        };
        for (offset, (raw, digest)) in suffix.rows.into_iter().enumerate() {
            if fingerprint(suffix.start + offset as u64, &raw) != digest {
                return false;
            }
            let Ok(row) = crate::store::coordination_write::parse_committed(&raw) else {
                return false;
            };
            if history.get_mut().fold(&row).is_err() {
                return false;
            }
        }
        prior.generation = generation;
        *cache = Some(prior);
        true
    }
}

#[cfg(test)]
mod tests;
