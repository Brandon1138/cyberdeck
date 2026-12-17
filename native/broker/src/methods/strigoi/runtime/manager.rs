//! Codex-only branch of prepareResident. Both configure and launch validate
//! against the current discovery snapshot. All probing runs off the reactor.
use super::*;
use crate::store::{self, JsonlOffsetReader};
use std::time::{Duration, Instant};

#[cfg_attr(not(test), derive(Default))]
pub(super) struct Resident {
    catalog: Mutex<Option<(Instant, Value)>>,
    preferences: Mutex<(JsonlOffsetReader, Policy)>,
}

#[cfg(not(test))]
fn discover() -> Value {
    use crate::providers::{
        codex::orchestrator_home::CodexOrchestratorHome,
        commands::HostCommandRunner,
        models::{CodexOrchestratorModelProbe, ProviderModelProbe},
        source_environment,
    };
    let source = source_environment();
    let dir = source
        .get("CODEX_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::home_dir().unwrap_or_default().join(".codex"));
    let (Ok(home), Ok(handle)) = (
        CodexOrchestratorHome::new(&dir),
        tokio::runtime::Handle::try_current(),
    ) else {
        return Value::Null;
    };
    CodexOrchestratorModelProbe {
        runner: &HostCommandRunner(handle),
        source: &source,
        home: Some(&home),
    }
    .list("codex")
}
#[cfg(test)]
fn discover() -> Value {
    Value::Null
}

#[derive(Default)]
struct Policy {
    line: usize,
    mode: Option<&'static str>,
}

impl Resident {
    pub(super) fn validate(&self, selection: &Value) -> Result<()> {
        let model = text(&selection["model"]);
        let effort = selection["effort"].as_str().unwrap_or("native-default");
        let mut catalog = self.catalog.lock();
        if catalog
            .as_ref()
            .is_none_or(|(t, _)| t.elapsed() >= Duration::from_secs(300))
        {
            *catalog = Some((Instant::now(), discover()));
        }
        let models = array(&catalog.as_ref().expect("populated").1["models"]);
        let fallback = models.is_empty() && matches!(model, "gpt-5.6-sol" | "gpt-5.6-terra");
        let entry = models.iter().find(|m| m["id"] == model);
        let unsupported = |s| RpcError::new("ORCHESTRATOR_SELECTION_UNSUPPORTED", s);
        if !fallback && entry.is_none() {
            return Err(unsupported(format!(
                "Unsupported orchestrator selection: codex:{model}"
            )));
        }
        if effort != "native-default"
            && entry.is_some_and(|m| {
                m["efforts"]
                    .as_array()
                    .is_some_and(|efforts| !efforts.iter().any(|e| e == effort))
            })
        {
            return Err(unsupported(format!(
                "codex:{model} does not support {effort} effort"
            )));
        }
        Ok(())
    }

    fn preference(&self, root: &Path) -> Result<Option<&'static str>> {
        let mut preferences = self.preferences.lock();
        let (reader, state) = &mut *preferences;
        let result = reader.scan(
            &root.join("preferences/provider-permissions.jsonl"),
            state,
            |s| *s = Policy::default(),
            |s, line, _, _| {
                s.line += 1;
                if line.trim().is_empty() {
                    return Ok(());
                }
                let row = jsjson::document(line)?;
                let invalid = StoreError::Invalid("Invalid provider permission preference");
                if row["recordType"] != "provider.permission-policy"
                    || !store::jobs::schema::uuid(text(&row["eventId"]))
                    || !text(&row["persistedAt"]).ends_with('Z')
                    || jsjson::date_parse_ms(text(&row["persistedAt"])).is_none()
                    || !matches!(
                        text(&row["provider"]),
                        "claude" | "codex" | "cursor" | "antigravity"
                    )
                {
                    return Err(invalid);
                }
                let mode = match text(&row["policy"]) {
                    "automatic" => "auto",
                    "permissioned" => "prompt",
                    _ => return Err(invalid),
                };
                if row["provider"] == "codex" {
                    s.mode = Some(mode);
                }
                Ok(())
            },
        );
        if let Err(e) = result {
            let n = state.line;
            *preferences = Default::default();
            return Err(match e {
                StoreError::Invalid(_) | StoreError::Json(_) => internal(format!(
                    "Invalid provider permission preference at line {n}"
                )),
                _ => store_error(e),
            });
        }
        Ok(state.mode)
    }

    pub(super) fn prepare(&self, selection: &Value, root: &Path) -> MethodResult {
        self.validate(selection)?;
        let mut r = selection.clone();
        if r.get("approvalMode").is_none()
            && let Some(mode) = self.preference(root)?
        {
            r["approvalMode"] = mode.into();
        }
        r["sandbox"] = "workspace-write".into();
        r["detached"] = true.into();
        r["role"] = "orchestrator".into();
        r["kind"] = "orchestrator".into();
        r["orchestratorScope"] = "fleet".into();
        r["name"] = "Strigoi".into();
        r["providerInstructions"] = include_str!("fleet.txt").into();
        Ok(r)
    }
}

#[cfg(test)]
#[test]
fn resident_policy_matches_typescript() {
    let golden = jsjson::parse(include_str!(
        "../../../../tests/oracles/rt-wire/resident.json"
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preferences/provider-permissions.jsonl");
    let manager = Resident::default();
    let mut body = String::new();
    for case in array(&golden["launches"]) {
        if let Some(policy) = case.get("policy") {
            let row = json!({"recordType":"provider.permission-policy","provider":"codex","policy":policy,
                "eventId":uuid::Uuid::new_v4().to_string(),"persistedAt":System.now()});
            body.push_str(&jsjson::stringify(&row).unwrap());
            body.push('\n');
            store::files::write_atomic_private_file(&path, format!("{body}{{")).unwrap();
        }
        let mut actual = manager.prepare(&golden["selection"], dir.path()).unwrap();
        assert!(text(&actual["providerInstructions"]).contains("cyberdeck_orchestrator_create"));
        remove(&mut actual, "providerInstructions");
        assert_eq!(
            jsjson::stringify(&actual).unwrap(),
            jsjson::stringify(&case["fields"]).unwrap()
        );
    }
    for model in array(&golden["models"]) {
        for effort in array(&golden["efforts"]) {
            manager
                .validate(&json!({"model":model,"effort":effort}))
                .unwrap();
        }
    }
    *manager.catalog.lock() = Some((
        Instant::now(),
        json!({"models":[{"id":"test","efforts":["low"]}]}),
    ));
    assert_eq!(
        manager
            .validate(&json!({"model":"test","effort":"high"}))
            .unwrap_err()
            .message,
        "codex:test does not support high effort"
    );
}

#[cfg(test)]
thread_local! {
    static NEXT_CATALOG: std::cell::Cell<Option<Value>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
impl Control {
    pub(crate) fn fixture_catalog(output: &str) {
        let models = crate::providers::models::parse_codex_model_catalog(output);
        NEXT_CATALOG.set(Some(json!({"models":models})));
    }
}

#[cfg(test)]
impl Default for Resident {
    fn default() -> Self {
        Self {
            catalog: Mutex::new(NEXT_CATALOG.take().map(|listing| (Instant::now(), listing))),
            preferences: Default::default(),
        }
    }
}
