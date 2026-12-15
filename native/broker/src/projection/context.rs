use std::path::PathBuf;

/// Immutable inputs. The registry owns the handles in projection::shared.
#[derive(Debug, Clone)]
pub struct ReadContext {
    /// Root of the (copied, never live) broker state directory.
    pub state_dir: PathBuf,
}
