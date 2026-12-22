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

/// A Strigoi model that is not a provider id: every launch, renewal included, resolves it to
/// the newest `gpt-<version>-astra` the live Codex listing offers. The stored selection keeps
/// the alias, so a newer Astra is picked up at the next renewal without reconfiguring.
pub(crate) const LATEST_ASTRA: &str = "latest-astra";

/// The newest Astra among `ids`, by numeric version; None when none is listed.
pub(crate) fn latest_astra<'a>(ids: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let version = |id: &str| -> Option<Vec<u64>> {
        let digits = id.strip_prefix("gpt-")?.strip_suffix("-astra")?;
        digits
            .split('.')
            .map(|part| {
                (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| part.parse().ok())
                    .flatten()
            })
            .collect()
    };
    let longer = |a: &[u64], b: &[u64]| -> std::cmp::Ordering {
        (0..a.len().max(b.len()))
            .map(|i| a.get(i).unwrap_or(&0).cmp(b.get(i).unwrap_or(&0)))
            .find(|o| o.is_ne())
            .unwrap_or(std::cmp::Ordering::Equal)
    };
    let mut best: Option<(&str, Vec<u64>)> = None;
    for id in ids {
        if let Some(v) = version(id)
            && best.as_ref().is_none_or(|(_, b)| longer(&v, b).is_gt())
        {
            best = Some((id, v));
        }
    }
    best.map(|(id, _)| id)
}

impl Resident {
    pub(super) fn validate(&self, selection: &Value) -> Result<()> {
        self.resolve(selection).map(drop)
    }

    /// The concrete model a resident launch uses: `latest-astra` becomes today's newest Astra.
    fn resolve(&self, selection: &Value) -> Result<String> {
        let mut catalog = self.catalog.lock();
        if catalog
            .as_ref()
            .is_none_or(|(t, _)| t.elapsed() >= Duration::from_secs(300))
        {
            *catalog = Some((Instant::now(), discover()));
        }
        let listing = &catalog.as_ref().expect("populated").1;
        let models = array(&listing["models"]);
        let unsupported = |s| RpcError::new("ORCHESTRATOR_SELECTION_UNSUPPORTED", s);
        let requested = text(&selection["model"]);
        let model = if requested == LATEST_ASTRA {
            latest_astra(models.iter().map(|m| text(&m["id"]))).ok_or_else(|| {
                let reason = listing["unavailable"]
                    .as_str()
                    .map(|r| format!(": {r}"))
                    .unwrap_or_default();
                unsupported(format!(
                    "No Astra model is available to resolve {LATEST_ASTRA}{reason}"
                ))
            })?
        } else {
            requested
        };
        let effort = selection["effort"].as_str().unwrap_or("native-default");
        let fallback = models.is_empty() && matches!(model, "gpt-5.6-sol" | "gpt-5.6-terra");
        let entry = models.iter().find(|m| m["id"] == model);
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
        Ok(model.to_owned())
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
                        "claude" | "codex" | "cursor" | "antigravity" | "grok"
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
        let model = self.resolve(selection)?;
        let mut r = selection.clone();
        r["model"] = model.into();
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

#[cfg(test)]
#[test]
fn latest_astra_resolves_newest_listed_astra_with_persistent_effort() {
    assert_eq!(
        latest_astra(["gpt-6-astra", "gpt-6.3-astra", "gpt-6.2-astra", "gpt-7-sol"]),
        Some("gpt-6.3-astra")
    );
    assert_eq!(
        latest_astra(["gpt-6.9-astra", "gpt-6.10-astra", "gpt-6.10-astra-mini"]),
        Some("gpt-6.10-astra")
    );
    assert_eq!(latest_astra(["gpt-6.2-sol", "astra", "gpt--astra"]), None);

    // The live listing names persistent per model; only Astra 6.3 offers it.
    let listing = r#"{"models":[
        {"slug":"gpt-6-astra","display_name":"GPT-6-Astra","visibility":"list","supported_reasoning_levels":[{"effort":"high"},{"effort":"ultra"}]},
        {"slug":"gpt-6.3-astra","display_name":"GPT-6.3-Astra","visibility":"list","supported_reasoning_levels":[{"effort":"high"},{"effort":"ultra"},{"effort":"persistent"}]},
        {"slug":"gpt-6.2-sol","display_name":"GPT-6.2-Sol","visibility":"list","supported_reasoning_levels":[{"effort":"low"}]}]}"#;
    let models = crate::providers::models::parse_codex_model_catalog(listing);
    assert_eq!(models[1]["efforts"], json!(["high", "ultra", "persistent"]));
    let manager = Resident::default();
    *manager.catalog.lock() = Some((Instant::now(), json!({ "models": models })));
    let dir = tempfile::tempdir().unwrap();
    let selection =
        json!({"provider":"codex","model":LATEST_ASTRA,"effort":"persistent","cwd":"/repo"});
    let prepared = manager.prepare(&selection, dir.path()).unwrap();
    assert_eq!(prepared["model"], "gpt-6.3-astra");
    assert_eq!(prepared["effort"], "persistent");
    assert_eq!(
        manager
            .validate(&json!({"model":"gpt-6-astra","effort":"persistent"}))
            .unwrap_err()
            .message,
        "codex:gpt-6-astra does not support persistent effort"
    );
    *manager.catalog.lock() = Some((
        Instant::now(),
        json!({"models":[],"unavailable":"codex is not on PATH"}),
    ));
    assert_eq!(
        manager.validate(&selection).unwrap_err().message,
        "No Astra model is available to resolve latest-astra: codex is not on PATH"
    );
}
