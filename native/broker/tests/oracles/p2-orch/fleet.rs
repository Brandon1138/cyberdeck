// Shared seed for the direct and two-client Fleet tests.
use serde_json::Value;
use std::path::Path;

pub fn seed(root: &Path) -> Value {
    let binding = jsjson::parse(include_str!("controllers.jsonl").lines().next().unwrap()).unwrap()
        ["binding"]
        .take();
    OrchestratorStore::new(root).put(&binding).unwrap();
    // A one-row change in a three-row snapshot is eligible for a delta.
    let edits = jsjson::parse(include_str!("../p2-fleet/edits.json")).unwrap();
    let mut catalog = String::new();
    for (i, line) in edits["before"][1]["body"]
        .as_str()
        .unwrap()
        .lines()
        .enumerate()
    {
        let mut row = jsjson::parse(line).unwrap();
        if i == 0 {
            row["snapshot"]["kind"] = "orchestrator".into();
            row["snapshot"]["id"] = binding["sessionId"].clone();
            row["snapshot"]["provider"] = binding["provider"].clone();
        }
        catalog.push_str(&jsjson::stringify(&row).unwrap());
        catalog.push('\n');
    }
    std::fs::create_dir(root.join("sessions")).unwrap();
    std::fs::write(root.join("sessions/catalog.jsonl"), catalog).unwrap();
    binding["sessionId"].clone()
}

pub fn check_delta(full: &Value, delta: &Value, id: &Value) {
    assert_eq!(
        full["snapshot"]["threads"][0]["controllerId"],
        "orchestrator:fleet"
    );
    assert_eq!(delta["kind"], "delta", "{delta}");
    assert_eq!(delta["baseVersion"], full["version"]);
    assert_eq!(
        delta["version"].as_str().unwrap().split(':').next(),
        full["version"].as_str().unwrap().split(':').next()
    );
    assert_eq!(delta["upsert"].as_array().unwrap().len(), 1);
    let row = &delta["upsert"][0];
    assert_eq!(row["record"]["id"], *id);
    assert!(row.get("controllerId").is_none());
}
