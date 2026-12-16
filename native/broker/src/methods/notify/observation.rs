use super::*;

impl Feed {
    // The recovered catalog has no live input surface. Record an honest hold
    // or terminal refusal before the queue receipt, never a synthetic render.
    pub(super) fn recovered_delivery(
        &self,
        next: &Value,
        worker: &Value,
        source: &str,
    ) -> MethodResult {
        let mut delivery = routing::recovered(worker);
        if self.shared.coordination.feed.get().is_none() {
            return Ok(delivery);
        }
        let id = text(&next["targetSessionId"]);
        let starting = delivery["state"] == "queued";
        let (label, data) = if starting {
            delivery["detail"] = json!(
                "Provider input readiness is unconfirmed; the instruction remains queued until a recognized empty composer appears. Inspect the provider if startup does not finish"
            );
            (
                "instruction held",
                json!({"instructionState":"queued","holdReason":"provider-starting",
                "detail":delivery["detail"],"source":source,"instructionId":next["id"]}),
            )
        } else {
            (
                "instruction undelivered",
                json!({"instructionState":"undelivered","holdReason":"worker-terminal",
                "executionState":worker["executionState"],"source":source,"instructionId":next["id"]}),
            )
        };
        let cursor = self
            .shared
            .transcript
            .lock()
            .reserve_cursor()
            .map_err(store_error)?;
        let event = json!({"id":self.clock.id(),"cursor":cursor,"sessionId":id,"occurredAt":self.now(),
            "kind":"lifecycle","source":"broker","text":label,"data":data});
        let controller = self
            .evidence
            .isolate_corruption(
                || {
                    Ok(self
                        .evidence
                        .read()?
                        .get("activeBinding")
                        .map(Agents::feed_controller))
                },
                None,
            )
            .map_err(store_error)?;
        self.evidence
            .record_event(&event, controller.as_deref())
            .map_err(store_error)?;
        self.shared
            .transcript
            .lock()
            .append_lifecycle(&event)
            .map_err(store_error)?;
        if starting {
            store::Journal::new(self.root())
                .append(&json!({"id":self.clock.id(),"type":"session.input",
                "sessionId":id,"occurredAt":self.now(),"data":{"bytes":0,"source":source,
                    "held":"provider-starting","detail":delivery["detail"]}}))
                .map_err(store_error)?;
        }
        Ok(delivery)
    }
}
