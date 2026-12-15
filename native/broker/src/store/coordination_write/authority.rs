//! Access the projection's one binding-to-controller mapping and recovered catalog.
//! No lease writer may infer authority from a parent session UUID.
use super::shared::Shared;
use serde_json::Value;
use std::sync::Arc;

pub(crate) fn controller(binding: &Value) -> Value {
    super::sessions::coordination::orchestrator_controller(binding)
}

pub(crate) fn sessions(shared: &Shared) -> crate::store::Result<Vec<Arc<Value>>> {
    Ok(shared.catalog()?.records.clone())
}
