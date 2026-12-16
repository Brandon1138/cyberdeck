//! Activity backfill consumes the same verified order from either a complete
//! store snapshot (standalone) or the writer's private read projection.
use super::*;
use crate::projection::sessions::history::History;
use parking_lot::Mutex;
use std::sync::Arc;

pub trait CoordinationSource {
    fn reconcile_into(&self, recorder: &mut AgentActivityStore);
}

impl CoordinationSource for WorkerCoordinationState {
    fn reconcile_into(&self, recorder: &mut AgentActivityStore) {
        recorder.reconcile_startup(self, Rows::Slice(&self.audits), Rows::Slice(&self.events));
    }
}

impl CoordinationSource for Option<Arc<Mutex<History>>> {
    fn reconcile_into(&self, recorder: &mut AgentActivityStore) {
        let Some(reader) = self else {
            if recorder.writable {
                let _ = recorder.note_gap(None);
            }
            return;
        };
        let history = reader.lock();
        recorder.reconcile_startup(
            &history.state,
            Rows::Audits(&history),
            Rows::Events(&history),
        );
    }
}

#[derive(Clone, Copy)]
pub(super) enum Rows<'a> {
    Slice(&'a [Value]),
    Audits(&'a History),
    Events(&'a History),
}

impl Rows<'_> {
    pub(super) fn visit(self, start: usize, visit: impl FnMut(&Value) -> Result<()>) -> Result<()> {
        match self {
            Self::Slice(rows) => rows[start..].iter().try_for_each(visit),
            Self::Audits(history) => history.audits_from(start, visit),
            Self::Events(history) => history.events_from(start, visit),
        }
    }

    pub(super) fn boundary(
        self,
        prior: &Value,
        fields: impl Fn(&Value) -> Value,
    ) -> Result<(usize, Value)> {
        let mut hash = Sha256::new();
        let mut skip = 0;
        let mut count = 0;
        self.visit(0, |row| {
            hash.update(wire::line(&fields(row))?);
            count += 1;
            if prior["count"] == count && prior["hash"] == checksum(&hash) {
                skip = count;
            }
            Ok(())
        })?;
        Ok((skip, json!({"count":count,"hash":checksum(&hash)})))
    }
}
