use super::*;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

const HEALTH: &str = "activity-health.json";
const MANIFEST_CHANGED: &str = "ACTIVITY_MANIFEST_CHANGED";
pub(super) fn remove(row: &mut Value, key: &str) {
    if let Some(obj) = row.as_object_mut() {
        obj.shift_remove(key);
    }
}
pub(super) fn publish_health(
    file: &Path,
    prior: Option<Version>,
    value: &Value,
) -> Result<Option<Version>> {
    check(version(file)? == prior, MANIFEST_CHANGED)?;
    files::write_atomic_private_file(file, wire::stringify(value)?)?;
    let stamp = version(file)?;
    check(stamp.is_some(), MANIFEST_CHANGED)?;
    Ok(stamp)
}
fn verified(path: &Path, len: u64, hash: &str, code: &'static str) -> Result<Version> {
    let file = File::open(path)?;
    let stamp = Version::from(file.metadata()?);
    check(stamp.size == len, code)?;
    verify(&file, len, hash, code)?;
    check(version(path)? == Some(stamp), code)?;
    Ok(stamp)
}

impl AgentActivityStore {
    pub(super) fn check_manifest(&self) -> Result<()> {
        let path = self.directory.join(HEALTH);
        check(
            self.stamps.get(&path) == Some(&version(&path)?),
            MANIFEST_CHANGED,
        )
    }
    pub(super) fn save(&mut self, next: Value) -> Result<()> {
        check(self.writable, "ACTIVITY_READ_ONLY")?;
        let file = self.directory.join(HEALTH);
        let stamp = publish_health(&file, self.stamps[&file], &next)?;
        self.manifest = next;
        self.refresh_sealed_bytes();
        self.stamps.insert(file, stamp);
        Ok(())
    }
    fn stage(&mut self, chunk: &mut Stage) -> Result<()> {
        if self.writable {
            let file = path(&self.directory, chunk.id);
            if !file.try_exists()? {
                files::write_atomic_private_file(&file, &chunk.body)?;
            }
            let stamp = verified(&file, chunk.len, &checksum(&chunk.hash), SEGMENT)?;
            self.stamps.insert(file, Some(stamp));
        }
        self.staged.push(chunk.finish());
        Ok(())
    }
    fn preserve_tail(
        &mut self,
        file: &File,
        before: Version,
        offset: u64,
        tail: &[u8],
    ) -> Result<()> {
        let id = number(&self.manifest, "active");
        let hash = wire::digest(tail);
        let marker = format!("{id}-{offset}-{hash}");
        let evidence = self
            .directory
            .join(format!("activity-torn-tail-{marker}.bin"));
        let marked = self.manifest["torn"] == marker;
        if !marked {
            self.dropped += 1;
            if self.writable {
                match fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&evidence)
                {
                    Ok(mut saved) => {
                        saved.write_all(tail)?;
                        files::sync_and_close(saved)?;
                        files::sync_and_close(File::open(&self.directory)?)?;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
                let mut next = self.manifest.clone();
                next["dropped"] = self.dropped.into();
                next["torn"] = marker.into();
                self.save(next)?;
            }
        }
        if self.writable || marked || evidence.try_exists()? {
            verified(
                &evidence,
                tail.len() as u64,
                &hash,
                "ACTIVITY_TORN_EVIDENCE_CONFLICT",
            )?;
        }
        if !self.writable {
            return Ok(());
        }
        let mut next = self.manifest.clone();
        remove(&mut next, "torn");
        if Version::from(file.metadata()?) != before
            || version(&path(&self.directory, id))? != Some(before)
        {
            next["dropped"] = self.dropped.saturating_sub(1).into();
            self.save(next)?;
            return Err(StoreError::Invalid(CHANGED));
        }
        file.set_len(offset)?;
        file.sync_all()?;
        self.save(next)
    }

    pub(super) fn scan(&mut self, id: u64, active: bool) -> Result<(u64, Sha256)> {
        let name = path(&self.directory, id);
        let before = version(&name)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(active && self.writable)
            .open(&name)?;
        let stamp = Version::from(file.metadata()?);
        check(before == Some(stamp), CHANGED)?;
        let mut reader = BufReader::with_capacity(65536, file.take(stamp.size));
        let mut hash = Sha256::new();
        let mut offset = 0;
        let mut last = 0;
        let mut line = Vec::new();
        let migrating = self.manifest["migrating"] == true;
        let target = crate::jsjson::js_number_to_index(&self.manifest["migrationTarget"])
            .unwrap_or_else(|| target(self.cap));
        let mut stage = Stage::default();
        while offset < stamp.size {
            line.clear();
            let len = reader
                .by_ref()
                .take(FRAME as u64 + 1)
                .read_until(b'\n', &mut line)?;
            check(len != 0, TRUNCATED)?;
            check(len <= FRAME, "ACTIVITY_FRAME_LIMIT")?;
            if !line.ends_with(b"\n") {
                break;
            }
            if len > 1 {
                check(std::str::from_utf8(&line).is_ok(), "ACTIVITY_INVALID_UTF8")?;
                let row = parse_event(&*crate::jsjson::document(&String::from_utf8_lossy(&line))?)?;
                let seq = number(&row, "sequence");
                check(last != 0 || id == 0 || seq == id, SEGMENT)?;
                check(seq > self.last, "ACTIVITY_JOURNAL_CONFLICT")?;
                if migrating {
                    if stage.len > 0 && stage.len + len as u64 > target {
                        self.stage(&mut stage)?;
                    }
                    stage.add(seq, &line);
                    if self.writable {
                        stage.body.extend_from_slice(&line);
                    }
                }
                last = seq;
                self.last = seq;
                if seq > number(&self.manifest, "through") {
                    let (segment, at) = if self.writable && migrating {
                        (stage.id, stage.len - len as u64)
                    } else {
                        (id, offset)
                    };
                    if let Some(proof) = self.index.add(&row, segment, at, &line)? {
                        self.chain.update(Some(&proof));
                    }
                    self.retained += 1;
                    self.sequence = seq;
                }
            }
            hash.update(&line);
            offset += len as u64;
        }

        check(version(&name)? == Some(stamp), CHANGED)?;
        if active {
            check(
                self.sequence >= number(&self.manifest, "sequence"),
                TRUNCATED,
            )?;
            check(
                if last == 0 {
                    id == 0 || id == self.sequence + 1
                } else {
                    last > number(&self.manifest, "through")
                },
                MANIFEST,
            )?;
        }
        if offset < stamp.size {
            check(active, SEGMENT)?;
            self.preserve_tail(reader.get_ref().get_ref(), stamp, offset, &line)?;
        }
        let current = if self.writable && offset < stamp.size {
            version(&name)?
        } else {
            Some(stamp)
        };
        if stage.len > 0 {
            let start = stage.id;
            let len = stage.len;
            let active_hash = stage.hash.clone();
            self.stage(&mut stage)?;
            if self.writable {
                self.verify_stamps()?;
                let mut chunks = std::mem::take(&mut self.staged);
                let copy = wire::digest(wire::stringify(&json!(chunks))?);
                chunks.pop();
                check(version(&name)? == current, CHANGED)?;
                let mut next = self.manifest.clone();
                next["migrating"] = false.into();
                next["active"] = start.into();
                next["sealed"] = chunks.into();
                next["sequence"] = self.sequence.into();
                next["migrated"] = json!({"id":id,"last":last,"bytes":offset,"hash":checksum(&hash),"copyHash":copy});
                self.save(next)?;
                return Ok((len, active_hash));
            }
        } else if self.writable && migrating {
            let mut next = self.manifest.clone();
            next["migrating"] = false.into();
            remove(&mut next, "migrationTarget");
            self.save(next)?;
            hash = Sha256::new();
            offset = 0;
        }
        self.stamps.insert(name, current);
        Ok((offset, hash))
    }
}
