//! Rust port of the Cyberdeck broker. See handoffs/rust-port-20261215/PLAN.md.
//!
//! Module ownership during Phase 1 (one track per module tree, to keep merges clean):
//! - `protocol`, `server`, `lifecycle`, `paths`  — track R1 (spine)
//! - `store`                                     — track R2 (persistence)
//! - `projection`, `methods`                     — track R3 (read path, Phase 1 wave 2)
pub mod lifecycle;
pub mod methods;
pub mod paths;
pub mod projection;
pub mod protocol;
pub mod server;
pub mod store;
