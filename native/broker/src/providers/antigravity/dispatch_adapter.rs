pub use super::super::cursor::dispatch_adapter::{DispatchOptions, Interpretation};
use super::super::{
    Environment, LaunchSpec, Result,
    cursor::dispatch_adapter::{DispatchProvider, JobDispatchAdapter, failed_exit},
};
use super::{
    commands,
    text_output::{DEFAULT_OUTPUT_LIMIT_BYTES, decode},
};

pub struct Antigravity;
pub type AntigravityJobDispatchAdapter = JobDispatchAdapter<Antigravity>;
pub struct AntigravityHeadlessOutcome {
    pub stdout: String,
    pub stderr: String,
}
impl DispatchProvider for Antigravity {
    type Output = AntigravityHeadlessOutcome;
    const ID: &'static str = "antigravity";
    const NAME: &'static str = "Antigravity";
    const DEFAULT_LIMIT: usize = DEFAULT_OUTPUT_LIMIT_BYTES;
    fn build(
        request: &serde_json::Value,
        source: &Environment,
        _partial: bool,
    ) -> Result<LaunchSpec> {
        commands::build_headless_command(request, source)
    }
    fn unverified(_: Self::Output) -> Interpretation {
        Interpretation::failed(
            "Antigravity plain-text result interpreter is unverified: agy documents no result envelope or exit-code contract, so text cannot be promoted to structured completion",
        )
    }
    fn interpret(
        out: Vec<u8>,
        err: Vec<u8>,
        code: i32,
        interpreter: &dyn Fn(Self::Output) -> Interpretation,
    ) -> Interpretation {
        let stdout = match decode(out) {
            Ok(s) => s,
            Err(e) => return Interpretation::failed(e.message),
        };
        let stderr = match decode(err) {
            Ok(s) => s,
            Err(e) => return Interpretation::failed(e.message),
        };
        if code != 0 {
            return failed_exit(Self::NAME, code, &stderr);
        }
        interpreter(AntigravityHeadlessOutcome { stdout, stderr })
    }
}
