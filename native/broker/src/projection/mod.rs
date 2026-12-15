//! Read models over the `store` layer. Ownership: `sessions` = R3a, `agents` = R3b,
//! `context` is shared and append-only (add fields, never change existing ones).
pub mod agents;
pub mod context;
pub mod sessions;
pub(crate) mod shared;
