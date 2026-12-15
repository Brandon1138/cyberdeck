use std::path::PathBuf;

/// Shared, immutable inputs for every read model. Tracks add their own lazily opened
/// store handles inside their own modules; this struct only carries what both need.
#[derive(Debug, Clone)]
pub struct ReadContext {
    /// Root of the (copied, never live) broker state directory.
    pub state_dir: PathBuf,
}
