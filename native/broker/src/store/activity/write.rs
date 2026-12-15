//! Single-owner transactions. Index rollback is disposable. Once publication
//! begins a failure forces a reload from the manifest before another write.
use super::*;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

struct Plan {
    through: u64,
    remove: u64,
    rotate: bool,
    bytes: i64,
}

impl AgentActivityStore {
    pub fn pin(&mut self, run: &str, pinned: bool) -> Result<()> {
        check(self.writable, "ACTIVITY_PIN_UNAVAILABLE")?;
        self.recover()?;
        check(valid_uuid(run), "Invalid UUID")?;
        let mut next = self.pins.clone();
        if pinned {
            next.insert(run.to_owned());
        } else {
            next.shift_remove(run);
        }
        check(next.len() <= 1024, "ACTIVITY_PIN_LIMIT")?;
        let body = wire::stringify(&json!(next.iter().collect::<Vec<_>>()))?;
        pins::replace(&self.directory, &body)?;
        self.pins = next;
        Ok(())
    }
    fn check_segment(&self, id: u64) -> Result<()> {
        let file = path(&self.directory, id);
        check(self.stamps.get(&file) == Some(&version(&file)?), CHANGED)
    }
    fn append_line(&mut self, line: &[u8]) -> Result<()> {
        let active = number(&self.manifest, "active");
        let name = path(&self.directory, active);
        self.check_manifest()?;
        self.check_segment(active)?;
        let mut file = files::open_private_append_file(&name)?;
        let before = Version::from(file.metadata()?);
        check(
            before.size == self.active_bytes && self.stamps[&name] == Some(before),
            CHANGED,
        )?;
        file.write_all(line)?;
        file.sync_all()?;
        let after = Version::from(file.metadata()?);
        check(
            after.size == self.active_bytes + line.len() as u64 && version(&name)? == Some(after),
            CHANGED,
        )?;
        self.stamps.insert(name, Some(after));
        files::close(file)?;
        self.active_bytes = after.size;
        self.active_hash.update(line);
        self.sequence += 1;
        Ok(())
    }
    fn retire(&mut self, through: u64, gap: Option<&[u8]>) -> Result<u64> {
        let name = self.directory.join("activity-retired.bin");
        let mut bytes = number(&self.manifest, "retiredBytes");
        let mut ledger = None;
        let mut write = |record: &[u8]| -> Result<()> {
            let file = match &mut ledger {
                Some(file) => file,
                None => {
                    if let Some(stamp) = self.stamps.get(&name) {
                        check(*stamp == version(&name)?, RETIRED)?;
                    }
                    let file = files::open_private_append_file(&name)?;
                    check(file.metadata()?.len() == bytes, RETIRED)?;
                    ledger.insert(file)
                }
            };
            file.write_all(record)?;
            self.retired_hash.update(record);
            bytes += record.len() as u64;
            Ok(())
        };
        if let Some(record) = gap {
            write(record)?;
        } else if through > number(&self.manifest, "through") {
            self.index.proofs(through, write)?;
        }
        if let Some(file) = ledger {
            files::sync_and_close(file)?;
            if !self.stamps.contains_key(&name) {
                files::sync_and_close(File::open(&self.directory)?)?;
            }
            self.stamps.insert(name.clone(), version(&name)?);
        }
        Ok(bytes)
    }
    pub(super) fn publish(
        &mut self,
        through: u64,
        dropped: u64,
        rotate: bool,
        gap: Option<&[u8]>,
    ) -> Result<()> {
        let mut active = number(&self.manifest, "active");
        self.check_segment(active)?;
        let mut sealed = list(&self.manifest, "sealed").to_vec();
        let boundary = sealed
            .last()
            .map_or_else(|| number(&self.manifest, "through"), |s| number(s, "last"));
        if rotate {
            sealed.push(json!({"id":active,"last":self.sequence,"bytes":self.active_bytes,"hash":checksum(&self.active_hash)}));
            active = self.sequence + 1;
            let name = path(&self.directory, active);
            let f = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&name)
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        StoreError::Invalid("ACTIVITY_UNEXPECTED_SEGMENT")
                    } else {
                        e.into()
                    }
                })?;
            files::sync_and_close(f)?;
            files::sync_and_close(File::open(&self.directory)?)?;
            self.stamps.insert(name.clone(), version(&name)?);
        }
        let (obsolete, sealed): (Vec<_>, Vec<_>) = sealed
            .into_iter()
            .partition(|s| number(s, "last") <= through);
        for s in &obsolete {
            self.check_segment(number(s, "id"))?;
        }
        let retired = self.retire(through, gap)?;
        if rotate || through > boundary {
            self.verify_projection()?;
        }
        let mut next = self.manifest.clone();
        next["sequence"] = self.sequence.into();
        next["dropped"] = dropped.into();
        next["through"] = through.into();
        next["active"] = active.into();
        next["sealed"] = sealed.into();
        next["retiredBytes"] = retired.into();
        next["retiredHash"] = checksum(&self.retired_hash).into();
        let reclaim = !obsolete.is_empty();
        if reclaim {
            next["reclaim"] = obsolete.into();
        } else {
            repair::remove(&mut next, "reclaim");
        }
        self.save(next)?;
        if rotate {
            self.active_bytes = 0;
            self.active_hash = Sha256::new();
        }
        if reclaim {
            self.check_layout(true)?;
        }
        Ok(())
    }
    fn plan(&self, incoming: u64, reserve: u64) -> Result<Plan> {
        check(incoming <= self.cap, "ACTIVITY_EVENT_TOO_LARGE")?;
        let cutoff = (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
            - 30 * 86_400_000;
        let cap = self.cap as i64 - incoming as i64 - reserve as i64;
        let sealed = list(&self.manifest, "sealed");
        let bytes = self.active_bytes
            + number(&self.manifest, "retiredBytes")
            + sealed.iter().map(|s| number(s, "bytes")).sum::<u64>();
        let mut plan = Plan {
            through: number(&self.manifest, "through"),
            remove: 0,
            rotate: self.active_bytes > 0 && self.active_bytes + incoming > target(self.cap),
            bytes: bytes as i64,
        };
        let mut segment = 0;
        self.index.oldest(|seq, observed, run, coord| {
            if self.pins.contains(run) || (observed >= cutoff && plan.bytes <= cap) {
                return Ok(false);
            }
            plan.remove += 1;
            plan.through = seq;
            if coord {
                plan.bytes += 64;
            }
            if let Some(s) = sealed.get(segment).filter(|s| s["last"] == seq) {
                plan.bytes -= number(s, "bytes") as i64;
                segment += 1;
            } else if seq == self.sequence {
                plan.bytes -= self.active_bytes as i64;
                plan.rotate = true;
            }
            Ok(true)
        })?;
        check(plan.bytes <= cap, "ACTIVITY_PINNED_CAPACITY")?;
        Ok(plan)
    }
    fn insert(&mut self, event: &Value, line: &[u8]) -> Result<()> {
        let mut reserve = self.index.bytes()?;
        loop {
            let plan = self.plan(line.len() as u64, reserve)?;
            self.index.begin()?;
            let result: Result<bool> = (|| {
                if plan.remove > 0 {
                    self.index.prepare_retirement(plan.through)?;
                }
                let (id, offset) = if plan.rotate {
                    (self.sequence + 1, 0)
                } else {
                    (number(&self.manifest, "active"), self.active_bytes)
                };
                let record = self.index.add(event, id, offset, line)?;
                reserve = self.index.bytes()?;
                if reserve + plan.bytes as u64 + line.len() as u64 > self.cap {
                    return Ok(false);
                }
                self.uncertain = true;
                if plan.remove > 0 || plan.rotate {
                    self.publish(plan.through, self.dropped + plan.remove, plan.rotate, None)?;
                    if plan.remove > 0 {
                        self.index.remove(plan.through)?;
                    }
                    self.dropped = number(&self.manifest, "dropped");
                }
                self.append_line(line)?;
                self.index.commit()?;
                self.uncertain = false;
                if let Some(proof) = record {
                    self.chain.update(Some(&proof));
                }
                Ok(true)
            })();
            if matches!(result, Ok(true)) {
                return Ok(());
            }
            self.index.rollback();
            result?;
        }
    }
    /// Post-commit coordination replay. A retired source is as final as a retained one.
    pub fn capture_projection(&mut self, mut input: Value) -> Result<bool> {
        check(self.writable, "ACTIVITY_READ_ONLY")?;
        self.recover()?;
        let result = (|| {
            if self.index.source(&input)?.is_some() {
                return Ok(false);
            }
            input["sequence"] = (self.sequence + 1).into();
            let event = parse_event(&input)?;
            let line = wire::line(&event)?;
            check(line.len() <= FRAME, "ACTIVITY_FRAME_LIMIT")?;
            self.insert(&event, &line)?;
            Ok(true)
        })();
        if result.is_err() {
            self.dropped = self.dropped.max(number(&self.manifest, "dropped")) + 1;
        }
        result
    }
    pub(crate) fn missing_session_key(source: &str) -> [u8; 32] {
        Sha256::digest(crate::jsjson::node_utf8(&format!("missing-session:{source}")).as_bytes())
            .into()
    }
    pub(crate) fn has_gap(&self, key: &[u8; 32]) -> Result<bool> {
        self.index.has_gap(key)
    }
    pub(super) fn note_gap(&mut self, source: Option<&str>) -> Result<()> {
        self.recover()?;
        let record = source.map(|s| {
            let mut record = [0; 64];
            record[..32].copy_from_slice(&Self::missing_session_key(s));
            record
        });
        if let Some(gap) = record
            && self.index.has_gap(&gap[..32])?
        {
            return Ok(());
        }
        self.index.begin()?;
        let result = (|| {
            if let Some(gap) = record {
                self.index.remember(&gap)?;
                check(
                    self.index.bytes()? + number(&self.health()?, "journalBytes") + 64 <= self.cap,
                    "ACTIVITY_PINNED_CAPACITY",
                )?;
            }
            self.uncertain = true;
            self.publish(
                number(&self.manifest, "through"),
                self.dropped + 1,
                false,
                record.as_ref().map(|r| r.as_slice()),
            )?;
            self.index.commit()?;
            self.dropped = number(&self.manifest, "dropped");
            self.uncertain = false;
            Ok(())
        })();
        if result.is_err() {
            self.index.rollback();
            self.generation += 1;
            if self.recover().and_then(|_| self.set_gap(true)).is_err() {
                self.uncertain = true;
            }
        }
        result
    }
    pub(super) fn set_gap(&mut self, value: bool) -> Result<()> {
        if (self.manifest["pendingGap"] == true) != value {
            let mut next = self.manifest.clone();
            next["pendingGap"] = value.into();
            self.save(next)?;
        }
        Ok(())
    }
}
