//! SQL writer retry index. Build independently from the validated envelopes,
//! never infer absence from an empty SQL lookup. Keep only the final address
//! and its exact envelope digest. Receipt results have unbounded size/depth.
use super::*;
use crate::jsjson;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct Receipts(HashMap<Box<str>, Address>);

struct Address {
    seq: usize,
    pos: usize,
    digest: [u8; 32],
}

impl Receipts {
    pub(crate) fn index(&mut self, row: &mut Document, seq: usize, digest: [u8; 32]) -> Result<()> {
        // Advance on every occurrence, including duplicate keys within one line.
        for (pos, receipt) in store::list(row, "receipts").iter().enumerate() {
            let key = store::string(receipt, "mutationId")?;
            self.0.insert(key.into(), Address { seq, pos, digest });
        }
        jsjson::discard(std::mem::replace(
            &mut row["receipts"],
            Value::Array(vec![]),
        ));
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn get(&self, db: &Database, key: &str) -> Result<Option<String>> {
        stable(db.validated.get())?;
        let Some(expected) = self.0.get(key) else {
            return Ok(None);
        };
        let tx = db.db.unchecked_transaction()?;
        db.current()?;
        // Absence or a dangling/stale head here is corruption, never a new mutation.
        let (seq, pos, raw): (usize, usize, Vec<u8>) = tx
            .prepare_cached(
                "SELECT h.seq,h.pos,t.line FROM heads h JOIN history t ON t.seq=h.seq
            WHERE h.kind='receipts' AND h.id=? AND h.secondary=''",
            )?
            .query_row([key], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        store::require(
            seq == expected.seq
                && pos == expected.pos
                && <[u8; 32]>::from(Sha256::digest(&raw)) == expected.digest,
        )?;
        let line = std::str::from_utf8(&raw).map_err(|_| store::corrupt())?;
        let envelope =
            Document(Log::Coordination(&db.path).record(line, seq, &mut SeenIds::default())?);
        let receipt = &envelope["receipts"][pos];
        store::require(store::string(receipt, "mutationId")? == key)?;
        let result = wire::stringify(receipt)?;
        db.current()?;
        tx.commit()?;
        stable(stamp(&db.path, false)? == db.version)?;
        Ok(Some(result))
    }
}
