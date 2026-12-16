//! Live append extension to the same transcript reader used for hydration.
//! Called under binding authority and Shared::transcript. Never replay the
//! segment to publish an individual receipt or reopen an independent ledger.
use super::*;

impl ThreadTranscriptStore {
    pub(crate) fn native_claimed(&mut self, id: &str, provider: &str, number: u64) -> Result<bool> {
        self.init()?;
        let key = format!("{id}:{provider}:{number}");
        Ok(self
            .metadata
            .as_ref()
            .expect("initialized")
            .native_ordinals
            .contains(key.as_str()))
    }
    pub(crate) fn fallback_claimed(
        &mut self,
        id: &str,
        provider: &str,
        number: u64,
    ) -> Result<bool> {
        Ok(self.native_claimed(id, provider, number)?
            || self
                .metadata
                .as_ref()
                .expect("initialized")
                .seen
                .contains_key(&format!("{id}:{provider}:fallback:{number}")))
    }

    pub(crate) fn original_receipt(&mut self, id: &str, semantic: &str) -> Result<Option<Value>> {
        let ledger = jsjson::Document(self.read_completion_ledger(id)?);
        if let Some(row) = list(&ledger, "turns")
            .iter()
            .chain(ledger.get("lastNativeTurn"))
            .find(|t| t["data"]["semanticTurnId"] == semantic)
        {
            return Ok(Some(jsjson::clone_value(row)));
        }
        let meta = self.metadata.as_ref().expect("initialized");
        if meta.retired.contains(id) {
            return Err(StoreError::Invalid("THREAD_RETIRED"));
        }
        if !meta.seen.contains_key(&format!("{id}:{semantic}")) {
            return Ok(None);
        }
        let mut cursor = 0;
        loop {
            let page = jsjson::Document(self.read(id, cursor, 1000)?);
            if let Some(row) = list(&page, "events")
                .iter()
                .find(|r| r["kind"] == "turn" && r["data"]["semanticTurnId"] == semantic)
            {
                return Ok(Some(jsjson::clone_value(row)));
            }
            let next = number(&page, "nextCursor");
            if next <= cursor {
                return Err(StoreError::Invalid("TURN_RECEIPT_UNAVAILABLE"));
            }
            cursor = next;
        }
    }

    pub(crate) fn append_session_event(&mut self, event: &Value) -> Result<()> {
        let id = string(event, "sessionId")?;
        self.init()?;
        let turn = event["kind"] == "turn";
        let rendered =
            event["kind"] == "instruction" && event["data"]["instructionState"] == "rendered";
        let previous = if turn || rendered {
            jsjson::Document(self.read_completion_ledger(id)?)
        } else {
            jsjson::Document::default()
        };
        if self
            .metadata
            .as_ref()
            .is_some_and(|m| m.retired.contains(id))
            && (turn || event["kind"] == "instruction")
        {
            return Err(StoreError::Invalid("THREAD_RETIRED"));
        }
        let row = jsjson::Document(wire::parse("thread", event)?);
        self.append_lifecycle(&row)?;
        let meta = self.metadata.as_mut().expect("initialized");
        if row["data"]["turnLedgerRetired"] == true {
            meta.hydrated.remove(id);
            return meta.remember(row);
        }
        if turn || rendered {
            meta.targets
                .restore(id, list(&previous, "instructionTargets"));
        }
        meta.remember(row)?;
        if !turn && !rendered {
            return Ok(());
        }
        let mut delta = meta
            .ledgers
            .swap_remove(id)
            .map(Ledger::value)
            .unwrap_or_default();
        if turn && !delta.is_null() {
            let n = number(&previous, "canonicalTurns")
                + u64::from(event["data"]["transport"] == "provider-native");
            delta["canonicalTurns"] = n.max(number(&event["data"], "canonicalTurns")).into();
        }
        let mut next = jsjson::Document(merge_worker_ledgers(&previous, &delta));
        next["instructionTargets"] = Value::Array(meta.targets.read(id));
        meta.targets.remove(id);
        // Never acknowledge a failed atomic ledger replacement. Require a
        // fresh hydration against the already-appended prefix on retry.
        if let Err(e) = self.ledgers.rebuild(id, &previous, &next) {
            self.metadata = None;
            return Err(e);
        }
        meta.hydrated.insert(id.into(), next);
        Ok(())
    }
}
