//! Blocking-worker ports for the writable composition root.
pub(crate) use super::workspace::trust_root;
use super::*;

pub(crate) fn granted(root: &Path, cwd: &str) -> bool {
    workspace::granted(root, cwd)
}

impl SessionCore {
    pub(crate) fn native_observation(
        &self,
        input: &CaptureWorkerTurns,
    ) -> Result<WorkerTurnObservation> {
        self.sample(input).map(|s| s.observation)
    }
}
