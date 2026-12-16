use super::*;

impl AgentActivityStore {
    pub(super) fn refresh_sealed_bytes(&mut self) {
        self.sealed_bytes = list(&self.manifest, "sealed")
            .iter()
            .map(|s| number(s, "bytes"))
            .sum();
    }

    pub(super) fn journal_bytes(&self) -> u64 {
        if self.manifest["migrating"] == true {
            // Only a read-only legacy view can still be staging segments.
            self.staged.iter().map(|s| number(s, "bytes")).sum()
        } else {
            self.active_bytes + number(&self.manifest, "retiredBytes") + self.sealed_bytes
        }
    }

    // A successful append (including retirement) advances sequence. A
    // rebuild advances generation even if the final sequence is unchanged.
    pub(crate) fn page_revision(&self) -> Option<(uuid::Uuid, u64, u64)> {
        (!self.uncertain).then_some((self.instance, self.generation, self.sequence))
    }

    pub fn health(&self) -> Result<Value> {
        let gap = self.manifest["pendingGap"] == true;
        Ok(
            json!({"degraded":self.dropped>0 || gap || self.uncertain,"dropped":self.dropped,"retained":self.retained,
            "journalBytes":self.journal_bytes(),"indexBytes":self.index_bytes,"capBytes":self.cap,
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
            let row = parse_event(&*crate::jsjson::document(&String::from_utf8_lossy(&buf))?)?;
            check(row["sequence"] == loc.sequence, "ACTIVITY_INDEX_CONFLICT")?;
            rows.push(row);
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jsjson;

    fn verify(store: &AgentActivityStore) {
        let health = store.health().unwrap();
        assert_eq!(health["retained"], store.index.count().unwrap());
        assert_eq!(health["indexBytes"], store.index.bytes().unwrap());
        let sealed = list(&store.manifest, "sealed")
            .iter()
            .map(|s| number(s, "bytes"))
            .sum::<u64>();
        assert_eq!(
            health["journalBytes"],
            sealed + store.active_bytes + number(&store.manifest, "retiredBytes")
        );
    }

    fn oracle() -> Value {
        jsjson::parse(include_str!(
            "../../../tests/oracles/perf-reads/activity.json"
        ))
        .unwrap()
    }

    #[test]
    fn committed_counters_match_ts_through_pin_duplicate_retirement_and_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let open = || AgentActivityStore::open_writable(tmp.path()).unwrap();
        let mut store = open();
        let f = oracle();
        let id = f["runId"].as_str().unwrap();
        for (i, step) in list(&f, "steps").iter().enumerate() {
            match step[0].as_str().unwrap() {
                "health" => (),
                "pin" => store.pin(id, step[1].as_bool().unwrap()).unwrap(),
                "append" => {
                    store.capture_projection(step[1].clone()).unwrap();
                }
                "reopen" => {
                    drop(store);
                    store = open();
                }
                _ => panic!("unexpected step"),
            }
            verify(&store);
            let health = store.health().unwrap();
            let page =
                json!({"events":store.read(id, 0, 100).unwrap(),"health":store.health().unwrap()});
            assert_eq!(
                jsjson::stringify(&json!([health, page])).unwrap(),
                jsjson::stringify(&f["snapshots"][i]).unwrap(),
                "step {i}"
            );
        }
    }

    #[test]
    fn rollback_and_gap_recovery_keep_only_committed_measurements() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = AgentActivityStore::open_writable(tmp.path()).unwrap();
        let row = oracle()["steps"][6][1].clone();
        store.note_gap(Some("one")).unwrap();
        store.note_gap(Some("one")).unwrap();
        verify(&store);
        let before = store.health().unwrap();
        // Reject after adding the tentative index location, before append.
        let name = path(tmp.path(), 0);
        let stamp = store.stamps.remove(&name).unwrap();
        assert!(store.capture_projection(row.clone()).is_err());
        assert!(store.uncertain);
        store.stamps.insert(name, stamp);
        verify(&store);
        assert_eq!(store.health().unwrap()["retained"], before["retained"]);
        assert!(
            store
                .read(row["runId"].as_str().unwrap(), 0, 1)
                .unwrap()
                .is_empty()
        );
        assert!(!store.uncertain);
        assert!(store.capture_projection(row).unwrap());
        verify(&store);
    }
}
