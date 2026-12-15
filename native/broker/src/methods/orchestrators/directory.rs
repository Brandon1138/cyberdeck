use crate::{
    projection::agents::Agents,
    store::{OrchestratorStore, Result},
};
use serde_json::{Value, json};

/// Wake and notice destinations always use the lease substrate's identity.
pub struct OrchestratorControllerDirectory<'a>(pub &'a mut OrchestratorStore);

impl OrchestratorControllerDirectory<'_> {
    pub fn identity(binding: &Value) -> Value {
        Agents::controller_identity(binding)
    }

    pub fn list_controllers(&mut self) -> Result<Vec<Value>> {
        Ok(self
            .0
            .list()?
            .iter()
            .map(|b| {
                json!({
                    "controller":Agents::controller_identity(b),"sessionId":b["sessionId"]
                })
            })
            .collect())
    }

    pub fn for_session(&mut self, id: &str) -> Result<Option<Value>> {
        Ok(self.0.find_by_session_id(id)?.as_ref().map(describe))
    }

    pub fn for_controller(&mut self, id: &str) -> Result<Option<Value>> {
        Ok(self
            .0
            .list()?
            .iter()
            .map(describe)
            .find(|d| d["controllerId"] == id))
    }
}

fn describe(binding: &Value) -> Value {
    let c = Agents::controller_identity(binding);
    let mut out = json!({"controllerId":c["controllerId"],"familyId":c["familyId"],"sessionId":binding["sessionId"]});
    if binding["kind"] == "resident" {
        out["resident"] = true.into();
    }
    out
}
