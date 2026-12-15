//! Access the projection's one binding-to-controller mapping.
//! No lease writer may infer authority from a parent session UUID.
use serde_json::Value;

pub(crate) fn controller(binding: &Value) -> Value {
    super::sessions::coordination::orchestrator_controller(binding)
}
