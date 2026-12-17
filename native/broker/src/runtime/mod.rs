//! Broker-owned process and live session boundaries. No RPC or store ownership.
pub mod assembly;
pub mod bus;
pub mod contract;
pub mod exec;
pub mod gateway;
pub mod input;
pub mod process;
pub mod registry;
pub mod retirement;
pub mod shell;
pub mod terminal;

pub use contract::*;
pub use process::{HostExecutor, PtyReplayBuffer, create_session_runtime};
pub(crate) fn timestamp() -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    time::OffsetDateTime::now_utc()
        .format(fmt)
        .expect("UTC format")
}
pub mod observe;
