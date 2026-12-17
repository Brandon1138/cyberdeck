//! Read models over the `store` layer. Ownership: `sessions` = R3a, `agents` = R3b,
//! `context` is shared and append-only (add fields, never change existing ones).
pub mod agents;
pub mod context;
#[path = "../store/coordination_write/authority.rs"]
pub mod coordination_authority;
#[cfg(test)]
mod perf_mem;
pub mod sessions;
pub(crate) mod shared;
