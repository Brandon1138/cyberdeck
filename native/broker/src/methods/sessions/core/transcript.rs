use super::super::retirement::controller_id;
use super::*;
const MAX: usize = 16 * 1024 * 1024 - 4096;

fn bound(s: &str, data: &mut Value) -> String {
    let bytes = jsjson::node_utf8(s);
    if bytes.len() <= MAX {
        return s.into();
    }
    let n = jsjson::utf16_len(s);
    data["storageOriginalLength"] = n.into();
    let marker = format!("\n\n[storage elision; original length: {n} characters]");
    let prefix = String::from_utf8_lossy(&bytes.as_bytes()[..MAX - marker.len()]);
    format!(
        "{}{}",
        prefix.strip_suffix('\u{fffd}').unwrap_or(&prefix),
        marker
    )
}
impl SessionCore {
    pub(super) fn ledger(&self, id: &str) -> store::Result<Value> {
        self.sessions
            .shared
            .transcript
            .lock()
            .read_completion_ledger(id)
    }
    // Binding authority precedes the shared transcript mutex. Continuity
    // receives the full original, and can invalidate caches synchronously.
    pub(super) fn append(&self, input: &Value) -> store::Result<Value> {
        self.writers
            .evidence
            .deletion_authority(|| self.append_owned(input))
    }
    fn append_owned(&self, input: &Value) -> store::Result<Value> {
        let shared = &self.sessions.shared;
        let cursor = shared.transcript.lock().reserve_cursor()?;
        let mut event = json!({"id":Uuid::new_v4().to_string(),"cursor":cursor,"sessionId":input["sessionId"],
            "occurredAt":now(),"kind":input["kind"],"source":input["source"]});
        let mut data = input.get("data").cloned().unwrap_or_else(|| json!({}));
        let bounded = input["text"].as_str().map(|s| bound(s, &mut data));
        if let Some(t) = input.get("text") {
            event["text"] = t.clone()
        }
        event["data"] = data;
        let evidence = &self.writers.evidence;
        let controller = evidence.read()?.get("activeBinding").map(controller_id);
        evidence.record_event(&event, controller.as_deref())?;
        if let Some(s) = bounded {
            event["text"] = s.into()
        }
        shared.transcript.lock().append_session_event(&event)?;
        Ok(event)
    }
    pub(super) fn commit(&self, o: &WorkerTurnObservation) -> store::Result<Vec<Value>> {
        let id = &o.session_id;
        self.writers.evidence.deletion_authority(||{
            let mut receipts=Vec::with_capacity(o.turns.len());
            for (i,t) in o.turns.iter().enumerate(){
                let semantic=format!("{}:{}",o.provider,t.provider_turn_id);
                let number=o.turn_number+i as u64;
                let shared=&self.sessions.shared;
                if t.transport == "terminal-replay-fallback"
                    && shared.transcript.lock().native_claimed(id, &o.provider, number)? {
                    continue;
                }
                if let Some(original)=shared.transcript.lock().original_receipt(id,&semantic)?{
                    receipts.push(json!({"text":original["text"],"data":original["data"]}));
                    continue
                }
                let ledger=jsjson::Document(self.ledger(id)?);
                let completed=ledger["completedTurns"].as_u64().unwrap_or_default();
                if t.transport=="terminal-replay-fallback"&&number<=completed{continue}
                if number!=completed+1{return Err(StoreError::Invalid("INSTRUCTION_TARGET_RETIREMENT_GAP"))}
                let mut data=json!({"semantic":true,"semanticTurnId":semantic,"provider":o.provider,
                    "transport":t.transport,"originalLength":jsjson::utf16_len(&t.text),
                    "turnNumber":number,"providerOccurredAt":t.provider_occurred_at});
                if matches!(o.provider.as_str(),"codex"|"claude"){
                    data["canonicalTurns"]=(ledger["canonicalTurns"].as_u64().unwrap_or(0)+u64::from(t.transport=="provider-native")).into()
                }
                if let Some(Value::Object(extra))=&t.data{
                    for (k,v) in extra{data[k]=v.clone()}
                }
                let source=if t.transport=="broker-lifecycle"{"broker"}else{"provider"};
                receipts.push(self.append_owned(&json!({"sessionId":id,"kind":"turn","source":source,"text":t.text,"data":data}))?);
            }
            Ok(receipts)
        })
    }
    pub(super) fn retire(&self, o: &WorkerTurnObservation) -> Result<()> {
        let rows = self.commit(o).map_err(store_err)?;
        if let ([receipt], [turn]) = (rows.as_slice(), o.turns.as_slice()) {
            let data = &receipt["data"];
            if data["turnNumber"] == o.turn_number
                && data["transport"] == "broker-lifecycle"
                && data["outcome"] == "cancelled"
                && data["semanticTurnId"] == format!("{}:{}", o.provider, turn.provider_turn_id)
                && turn.data.as_ref().is_some_and(|expected| {
                    data["instructionId"] == expected["instructionId"]
                        && data["instructionTargets"] == expected["instructionTargets"]
                })
            {
                return Ok(());
            }
        }
        Err(Error::new(
            "INSTRUCTION_TARGET_RETIREMENT_FAILED",
            "INSTRUCTION_TARGET_RETIREMENT_FAILED",
        ))
    }
}
