//! Phase-1 read methods. Ownership: `sessions` = track R3a, `agents` = track R3b.
//! Each submodule exposes `register(&mut MethodRegistry, Arc<ReadContext>)`.
pub mod agents;
pub mod sessions;
