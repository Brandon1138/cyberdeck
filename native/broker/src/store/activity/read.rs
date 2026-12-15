use super::*;

impl AgentActivityStore {
    pub fn health(&self) -> Result<Value> {
        let gap = self.manifest["pendingGap"] == true;
        let bytes = if self.manifest["migrating"] == true {
            self.staged.iter().map(|s| number(s, "bytes")).sum()
        } else {
            self.active_bytes
                + number(&self.manifest, "retiredBytes")
                + list(&self.manifest, "sealed")
                    .iter()
                    .map(|s| number(s, "bytes"))
                    .sum::<u64>()
        };
        Ok(
            json!({"degraded":self.dropped>0 || gap || self.uncertain,"dropped":self.dropped,"retained":self.index.count()?,
            "journalBytes":bytes,"indexBytes":self.index.bytes()?,"capBytes":self.cap,
            "pinned":self.pins.len(),"uncertain":self.uncertain,"pendingGap":gap}),
        )
    }
    pub(super) fn verify_projection(&self) -> Result<()> {
        self.verify_stamps()?;
        // Even a matching stamp is insufficient to vouch for a mutable
        // prefix. Hash exactly the committed bytes, excluding any crash tail.
        let name = path(&self.directory, number(&self.manifest, "active"));
        if self.stamps.get(&name).is_some_and(Option::is_some) {
            let file = File::open(&name)?;
            if self.writable {
                check(file.metadata()?.len() == self.active_bytes, CHANGED)?;
            }
            verify(
                &file,
                self.active_bytes,
                &checksum(&self.active_hash),
                CHANGED,
            )?;
            check(self.stamps.get(&name) == Some(&version(&name)?), CHANGED)?;
        }
        Ok(())
    }

    pub(super) fn recover(&mut self) -> Result<()> {
        if !self.uncertain {
            return Ok(());
        }
        let mut next = Self::load(&self.directory, self.cap, self.writable)
            .map_err(|_| StoreError::Invalid("ACTIVITY_STORE_UNCERTAIN"))?;
        next.generation = self.generation + 1;
        next.dropped = next.dropped.max(self.dropped);
        if self.manifest["pendingGap"] == true {
            next.manifest["pendingGap"] = true.into();
        }
        if self.writable && next.dropped > number(&next.manifest, "dropped") {
            next.publish(number(&next.manifest, "through"), next.dropped, false, None)?;
        }
        *self = next;
        Ok(())
    }
    pub fn restore_projection(&mut self) -> Result<Value> {
        self.uncertain |= self.verify_projection().is_err();
        self.recover()?;
        let mut value = json!({"generation":self.generation});
        if self.manifest["pendingGap"] != true
            && let Some(prefix) = &self.chain.prefix
        {
            value["prefix"] = prefix.clone().into();
        }
        Ok(value)
    }
    pub fn source_status(&mut self, event: &Value) -> Result<Option<&'static str>> {
        self.recover()?;
        self.index.source(event)
    }
    pub fn read(&mut self, run: &str, after: u64, limit: usize) -> Result<Vec<Value>> {
        self.page(false, run, after, limit)
    }
    pub fn read_session(&mut self, id: &str, after: u64, limit: usize) -> Result<Vec<Value>> {
        self.page(true, id, after, limit)
    }
    fn page(&mut self, session: bool, id: &str, after: u64, limit: usize) -> Result<Vec<Value>> {
        check((1..=1000).contains(&limit), "ACTIVITY_READ_LIMIT")?;
        check(after <= 9_007_199_254_740_991, "ACTIVITY_READ_CURSOR")?;
        self.recover()?;
        let mut rows = Vec::new();
        let mut current: Option<(u64, File)> = None;
        for loc in self.index.page(session, id, after, limit)? {
            if current.as_ref().is_none_or(|(id, _)| *id != loc.segment) {
                let name = path(&self.directory, loc.segment);
                let file = File::open(&name)?;
                let stamp = Version::from(file.metadata()?);
                if self.stamps.get(&name) != Some(&Some(stamp)) || version(&name)? != Some(stamp) {
                    check(
                        loc.segment == number(&self.manifest, "active")
                            && stamp.size > self.active_bytes,
                        CHANGED,
                    )?;
                    verify(
                        &file,
                        self.active_bytes,
                        &checksum(&self.active_hash),
                        CHANGED,
                    )?;
                }
                current = Some((loc.segment, file));
            }
            check(loc.bytes <= FRAME, "ACTIVITY_FRAME_LIMIT")?;
            let mut buf = vec![0; loc.bytes];
            let (_, file) = current.as_ref().ok_or_else(super::super::corrupt)?;
            check(file.read_at(&mut buf, loc.offset)? == loc.bytes, TRUNCATED)?;
            check(Sha256::digest(&buf).as_slice() == loc.hash, CHANGED)?;
            let row = wire::parse(
                "activity",
                &*crate::jsjson::document(&String::from_utf8_lossy(&buf))?,
            )?;
            check(row["sequence"] == loc.sequence, "ACTIVITY_INDEX_CONFLICT")?;
            rows.push(row);
        }
        Ok(rows)
    }
}
