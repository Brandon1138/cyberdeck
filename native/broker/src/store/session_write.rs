//! Versioned appends and reference-chain proofs for sessions/catalog.jsonl.
use super::*;
use crate::store::files::{self, ensure_private_directory, open_private_append_file};
use std::fs::{File, Permissions};
use std::io::Write;
use std::os::unix::fs::{FileExt, PermissionsExt};
use uuid::Uuid;

const BEFORE: StoreError = StoreError::Changed("Session catalog changed before append");
const DURING: StoreError = StoreError::Changed("Session catalog changed during append");

fn matches(file: &File, from: &Checkpoint, through: &Checkpoint) -> Result<bool> {
    let mut position = from.start.saturating_sub(1);
    let mut buffer = vec![0u8; (through.end - position).min(65536) as usize];
    let mut seed = from.seed.clone();
    let mut hash = Sha256::new();
    hash.update(&seed);
    while position < through.end {
        let len = buffer.len().min((through.end - position) as usize);
        let count = file.read_at(&mut buffer[..len], position)?;
        if count == 0 {
            return Ok(false);
        }
        let chunk = &buffer[..count];
        let mut start = usize::from(position < from.start);
        if start > 0 && chunk[0] != b'\n' {
            return Ok(false);
        }
        position += count as u64;
        if position == through.end && chunk[count - 1] != b'\n' {
            return Ok(false);
        }
        let offset = start;
        for newline in memchr::memchr_iter(b'\n', &chunk[offset..]).map(|i| i + offset) {
            hash.update(&chunk[start..=newline]);
            seed = hex::encode(hash.finalize_reset());
            hash.update(&seed);
            start = newline + 1;
        }
        hash.update(&chunk[start..]);
    }
    Ok(seed == through.hash)
}

impl SessionStore {
    pub(super) fn sync_existing(
        &mut self,
        expected: Option<Version>,
        verify: Option<(&str, &str)>,
    ) -> Result<()> {
        let mut version = expected.ok_or(CHANGED)?;
        ensure_private_directory(self.path().parent().ok_or(CHANGED)?)?;
        let file = File::open(self.path())?;
        let meta = file.metadata()?;
        let private = meta.permissions().mode() & 0o7777 == 0o600;
        if Version::from(meta) != version {
            return Err(CHANGED);
        }
        if !private {
            file.set_permissions(Permissions::from_mode(0o600))?;
            version = file.metadata()?.into();
            if let Some((id, hash)) = verify {
                self.read(false)?;
                if self.index.as_ref().and_then(|i| i.hash(id)) != Some(hash) {
                    return Err(CHANGED);
                }
            }
        }
        file.sync_all()?;
        self.sync_directory()?;
        self.check(Some(version))?;
        files::close(file)?;
        self.synced = Some(version);
        Ok(())
    }

    fn verify(
        &self,
        expected: Version,
        from: &Checkpoint,
        tail: &Checkpoint,
        writer: Option<&File>,
    ) -> Result<bool> {
        let file = File::open(self.path())?;
        if Version::from(file.metadata()?) != expected {
            return Err(CHANGED);
        }
        let valid = matches(&file, from, tail)?;
        // An edited prefix may orphan a new reference. Roll back only our
        // byte-identical last line, and only while the same file is current.
        let retract =
            !valid && writer.is_some() && expected.size == tail.end && matches(&file, tail, tail)?;
        self.check(Some(expected))?;
        if retract && let Some(writer) = writer {
            writer.set_len(tail.start)?;
            writer.sync_all()?;
        }
        files::close(file)?;
        Ok(valid)
    }

    fn index_for_put(&mut self, id: &str) -> Result<Index> {
        let mut index = self.current()?;
        let bytes = index.bytes();
        if !index.validated
            && let Some(e) = index.entries.get_mut(id)
            && e.checked_at != bytes
        {
            if !self.verify(index.file.ok_or(CHANGED)?, e.earliest(), &index.tail, None)? {
                self.read(false)?;
                return self.current();
            }
            e.checked_at = bytes;
        }
        Ok(index)
    }

    pub fn put(&mut self, record: &Value) -> Result<()> {
        let data = normalize(record)?;
        self.run(|s| {
            let id = string(&data, "id")?;
            let index = s.index_for_put(id)?;
            let previous = index.entries.get(id);
            let hash = wire::digest(wire::stringify(&data)?);
            if index.hash(id) == Some(hash.as_str()) {
                let version = index.file;
                s.index = Some(index);
                if s.synced != version {
                    s.sync_existing(version, Some((id, &hash)))?;
                }
                return Ok(());
            }
            let next = Fingerprint::of(&data, hash)?;
            let mut snapshot = data.clone();
            let mut referenced = [false; 2];
            if let Some(old) = previous
                && index.tail.end - old.earliest().end < (512 * 1024).max(2 * index.live)
            {
                for (i, key) in FIELDS.into_iter().enumerate() {
                    if let Some(hash) = &next.fields[i]
                        && old.data.fields[i].as_ref() == Some(hash)
                    {
                        snapshot[key] = json!({"sha256":hash});
                        referenced[i] = true;
                    }
                }
            }
            let body = encode(&Uuid::new_v4().to_string(), &timestamp(), &snapshot)?;
            s.append(index, &body, id, Some((&data, next)), referenced)
        })
    }

    pub fn delete(&mut self, id: &str) -> Result<()> {
        let row = wire::parse(
            "deletion",
            &json!({"schemaVersion":2,"recordType":"session.deleted",
            "eventId":Uuid::new_v4().to_string(),"persistedAt":timestamp(),"sessionId":id}),
        )?;
        self.run(|s| {
            let index = s.current()?;
            s.append(index, &wire::line(&row)?, id, None, [false; 2])
        })
    }

    fn append(
        &mut self,
        mut index: Index,
        body: &[u8],
        id: &str,
        put: Option<(&Value, Fingerprint)>,
        referenced: [bool; 2],
    ) -> Result<()> {
        let based_on = index.hash(id).map(str::to_owned);
        if index.bytes() != index.tail.end {
            // A torn suffix requires a self-contained replacement, not truncation.
            self.rewrite_current()?;
            index = self.current()?;
        }
        let live = index.live_after(id, put.as_ref().map(|(_, entry)| entry));
        if index.bytes() + body.len() as u64 > (4 * live).max(64 * 1024 * 1024)
            && self.ready_to_compact()
        {
            if self.try_compact(&index, Some((id, put.as_ref().map(|(r, _)| *r))))? {
                return Ok(());
            }
            index = self.current()?;
        }

        let mut file = open_private_append_file(self.path())?;
        let before = Version::from(file.metadata()?);
        if !index.private {
            self.read(false)?;
            index = self.current()?;
        }
        if index.hash(id) != based_on.as_deref()
            || index.bytes() != index.tail.end
            || index.file.map_or(before.size != 0, |v| v != before)
            || version(self.path())? != Some(before)
        {
            return Err(BEFORE);
        }
        self.needs_sync = true;
        file.write_all(body)?;
        let written = Version::from(file.metadata()?);
        file.sync_all()?;
        if index.file.is_none() || self.synced != index.file {
            self.sync_directory()?;
        }
        let after = Version::from(file.metadata()?);
        let row = index.tail.next(&body[..body.len() - 1]);
        let previous = index.entries.get(id);
        let from = previous.map_or(row.as_ref(), Indexed::earliest);
        if after.size != row.end || !self.verify(after, from, &row, Some(&file))? {
            return Err(DURING);
        }
        if written != after {
            self.read(false)?;
            self.sync_existing(Some(after), None)?;
        } else {
            let evidence = std::array::from_fn(|i| match previous {
                Some(e) if referenced[i] => e.evidence[i].clone(),
                _ => row.clone(),
            });
            index.validated = false;
            index.lines += 1;
            index.tail = row;
            index.file = Some(after);
            index.live = live;
            if let Some((_, data)) = put {
                index.entries.insert(
                    id.to_owned(),
                    Indexed {
                        data,
                        evidence,
                        checked_at: after.size,
                    },
                );
            } else {
                index.entries.shift_remove(id);
            }
            self.index = Some(index);
            self.synced = Some(after);
        }
        files::close(file)?;
        self.needs_sync = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn retracts_only_an_unmodified_own_tail_after_a_prefix_edit() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let writer = open_private_append_file(store.path()).unwrap();
        let entry = Checkpoint::default().next(b"first");
        let row = entry.next(b"last");
        for (contents, remaining) in [
            ("other\nlast\n", "other\n"),
            ("other\ngone\n", "other\ngone\n"),
            ("other\nlast\nmore\n", "other\nlast\nmore\n"),
            ("other last\n", "other last\n"),
        ] {
            fs::write(store.path(), contents).unwrap();
            let version = Version::from(writer.metadata().unwrap());
            assert!(!store.verify(version, &entry, &row, Some(&writer)).unwrap());
            assert_eq!(fs::read_to_string(store.path()).unwrap(), remaining);
        }
    }

    #[test]
    fn validates_a_reference_chain_across_multiple_read_buffers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proof");
        let mut bytes = Vec::new();
        let mut tail = Arc::new(Checkpoint::default());
        let mut from = None;
        for len in [5, 65535, 65536, 0, 131080, 12] {
            let body = vec![b'x'; len];
            tail = tail.next(&body);
            if len == 65535 {
                from = Some(tail.clone())
            }
            bytes.extend(body);
            bytes.push(b'\n');
        }
        let start = from.unwrap();
        fs::write(&path, &bytes).unwrap();
        let file = File::open(&path).unwrap();
        assert!(matches(&file, &start, &tail).unwrap());
        bytes[65539] = b'y';
        fs::write(&path, &bytes).unwrap();
        assert!(!matches(&file, &start, &tail).unwrap());
    }
}
