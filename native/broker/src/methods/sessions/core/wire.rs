//! Blocking-worker ports for the writable composition root.
pub(crate) use super::workspace::trust_root;
use super::*;

pub(crate) fn granted(root: &Path, cwd: &str) -> bool {
    workspace::granted(root, cwd)
}

impl SessionCore {
    /// Trust an empty folder that this live agent made, for one launch.
    pub(crate) fn vouch(&self, agent: &str, cwd: &str) -> Option<workspace::Vouch> {
        let session = self.registry().session(agent).ok()?;
        let since = {
            let r = session.lock();
            if r.record["executionState"] != "active" || r.stop_requested {
                return None;
            }
            jsjson::date_parse_ms(text(&r.record["createdAt"]))
        };
        self.vouched.hold(cwd, since)
    }
    pub(crate) fn native_observation(
        &self,
        input: &CaptureWorkerTurns,
    ) -> Result<WorkerTurnObservation> {
        self.sample(input).map(|s| s.observation)
    }
}
