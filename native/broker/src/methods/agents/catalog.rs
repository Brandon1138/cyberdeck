//! Two discovery contexts. The first-party Codex listing must never answer a worker query.
use super::live::*;
use crate::providers::{
    self,
    commands::{CommandRequest, CommandRunner},
    models::{
        AntigravityModelProbe, CodexOrchestratorModelProbe, CursorModelProbe, ProviderModelProbe,
        parse_codex_model_catalog, parse_model_listing,
    },
};
use std::{
    sync::LazyLock,
    time::{Duration, Instant},
};

pub(crate) static CONTRACT: LazyLock<Value> =
    LazyLock::new(|| jsjson::parse(include_str!("contracts.json")).expect("provider contracts"));

#[derive(Default)]
pub(crate) struct Catalog {
    cache: Mutex<Option<(Instant, Arc<Vec<Value>>)>>,
    #[cfg(test)]
    pub(crate) mock: Option<Arc<dyn CommandRunner>>,
}

fn listing(runner: &dyn CommandRunner, provider: &str, orc: bool) -> Value {
    if provider == "grok" {
        return providers::models::GrokModelProbe(runner).list(provider);
    }
    if provider == "cursor" {
        return CursorModelProbe(runner).list(provider);
    }
    if provider == "antigravity" {
        return AntigravityModelProbe(runner).list(provider);
    }
    if orc && provider == "codex" && cfg!(test) {
        return json!({"unavailable":"isolated Codex home unavailable in fixture"});
    }
    if orc && provider == "codex" {
        let source = providers::source_environment();
        let dir = source
            .get("CODEX_HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::home_dir().unwrap_or_default().join(".codex"));
        let home = match providers::codex::orchestrator_home::CodexOrchestratorHome::new(&dir) {
            Ok(h) => h,
            Err(e) => {
                return json!({"unavailable":format!("First-party Codex model discovery failed: {e}")});
            }
        };
        return CodexOrchestratorModelProbe {
            runner,
            source: &source,
            home: Some(&home),
        }
        .list(provider);
    }
    let (executable, args): (&str, &[&str]) = match provider {
        "codex" => ("codex", &["debug", "models"]),
        "antigravity" => ("agy", &["models"]),
        _ => {
            return json!({"unavailable":"the claude CLI advertises no model-listing subcommand, so its models cannot be observed"});
        }
    };
    let label = format!("{executable} {}", args.join(" "));
    let request = CommandRequest {
        executable,
        args,
        cwd: "/",
        env: None,
        timeout_ms: 10_000,
        max_buffer: 8 * 1024 * 1024,
    };
    match runner.run(request) {
        Err(err) => json!({"unavailable":format!("{label} failed: {}",err.message)}),
        Ok(stdout) => {
            let models = if provider == "codex" {
                parse_codex_model_catalog(&stdout)
            } else {
                parse_model_listing(&stdout)
            };
            if models.is_empty() {
                json!({"unavailable":format!("{label} printed no recognizable model ids")})
            } else {
                json!({"models":models})
            }
        }
    }
}

fn resolve(mut entry: Value, listing: Value, observed: &str) -> Value {
    if let Some(reason) = listing.get("unavailable") {
        entry["source"] = "fallback-catalog".into();
        entry["fallbackReason"] = reason.clone();
    } else {
        let mut labels = json!({});
        let mut efforts = json!({});
        let mut models = vec![];
        for m in array(&listing["models"]) {
            let id = text(&m["id"]);
            models.push(m["id"].clone());
            if let Some(v) = m.get("label") {
                labels[id] = v.clone();
            }
            if let Some(v) = m.get("efforts") {
                efforts[id] = v.clone();
            }
        }
        let map = entry.as_object_mut().expect("catalog entry");
        map.shift_remove("modelLabels");
        map.shift_remove("modelEfforts");
        entry["models"] = models.into();
        if entry["provider"] == "grok" {
            let mut levels = Vec::new();
            for choices in efforts.as_object().into_iter().flat_map(|m| m.values()) {
                for value in array(choices) {
                    if !levels.contains(value) {
                        levels.push(value.clone());
                    }
                }
            }
            entry["efforts"] = levels.into();
        }
        if labels != json!({}) {
            entry["modelLabels"] = labels;
        }
        if efforts != json!({}) {
            entry["modelEfforts"] = efforts;
        }
        entry["source"] = "provider-query".into();
        entry["observedAt"] = observed.into();
    }
    entry
}
impl Catalog {
    // All callers run on the blocking pool. One probe per provider, coalesced even on failure.
    pub(crate) fn all(&self, orc: bool) -> Arc<Vec<Value>> {
        let mut cache = self.cache.lock();
        if let Some((at, data)) = &*cache
            && at.elapsed() < Duration::from_secs(300)
        {
            return data.clone();
        }
        let observed = now();
        #[cfg(not(test))]
        let runner: Arc<dyn CommandRunner> = Arc::new(providers::commands::HostCommandRunner(
            tokio::runtime::Handle::current(),
        ));
        #[cfg(test)]
        let runner = self.mock.clone().unwrap_or_else(|| Arc::new(NoCommands));
        let entries = std::thread::scope(|scope| {
            let entries = array(&CONTRACT["workers"]).iter().filter(|e| {
                !orc || array(&CONTRACT["orchestrators"])
                    .iter()
                    .any(|o| o["provider"] == e["provider"])
            });
            entries
                .clone()
                .map(|entry| {
                    let runner = runner.clone();
                    scope.spawn(move || listing(&*runner, text(&entry["provider"]), orc))
                })
                .collect::<Vec<_>>()
                .into_iter()
                .zip(entries)
                .map(|(task, entry)| {
                    resolve(
                        entry.clone(),
                        task.join()
                            .unwrap_or_else(|_| json!({"unavailable":"Provider listing failed"})),
                        &observed,
                    )
                })
                .collect::<Vec<_>>()
        });
        let result = Arc::new(entries);
        *cache = Some((Instant::now(), result.clone()));
        result
    }

    pub(crate) fn validate_peer(&self, p: &Value) -> Result<(), RpcError> {
        let catalog = self.all(true);
        let provider = text(&p["provider"]);
        let model = text(&p["model"]);
        let live = catalog
            .iter()
            .find(|c| c["provider"] == provider && c["source"] == "provider-query");
        let declared = array(&CONTRACT["orchestrators"])
            .iter()
            .find(|c| c["provider"] == provider);
        let code = "ORCHESTRATOR_SELECTION_UNSUPPORTED";
        if !live
            .or(declared)
            .is_some_and(|c| array(&c["models"]).contains(&p["model"]))
        {
            return Err(RpcError::new(
                code,
                format!("Unsupported orchestrator selection: {provider}:{model}"),
            ));
        }
        if let Some(effort) = p["effort"].as_str() {
            let declared_efforts = if provider == "grok" {
                live.and_then(|c| c["modelEfforts"][model].as_array())
                    .map(Vec::as_slice)
            } else {
                declared.map(|c| array(&c["efforts"]))
            };
            let slug_mismatch = provider == "antigravity"
                && live.is_some()
                && declared_efforts.is_some_and(|efforts| {
                    efforts
                        .iter()
                        .map(text)
                        .filter(|s| *s != "native-default")
                        .find(|s| model.ends_with(&format!("-{s}")))
                        .is_some_and(|s| s != effort)
                });
            if !declared_efforts.is_some_and(|a| a.contains(&p["effort"]))
                || live
                    .and_then(|c| c["modelEfforts"][model].as_array())
                    .is_some_and(|a| !a.contains(&p["effort"]))
                || slug_mismatch
            {
                return Err(RpcError::new(
                    code,
                    format!("{provider}:{model} does not support {effort} effort"),
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn validate_worker(&self, p: &Value) -> Result<(), RpcError> {
        let catalog = self.all(false);
        let provider = text(&p["provider"]);
        let model = text(&p["model"]);
        let effort = text(&p["effort"]);
        let Some(c) = catalog.iter().find(|c| c["provider"] == provider) else {
            return Err(RpcError::new(
                "MODEL_NOT_ADVERTISED",
                format!("Provider {provider} has no advertised autonomous-worker capability"),
            ));
        };
        if provider == "codex"
            && let Some(alias) = match model {
                "sol" | "terra" | "luna" => Some(format!("gpt-5.6-{model}")),
                "spark" => Some("gpt-5.3-codex-spark".into()),
                _ => None,
            }
        {
            return Err(RpcError::new(
                "MODEL_ID_NOT_CANONICAL",
                format!("Codex model label {model} is not a launch ID; use {alias}"),
            ));
        }
        if provider == "antigravity" && model == "gemini-3.6-flash" {
            return Err(RpcError::new(
                "MODEL_ID_NOT_CANONICAL",
                "Antigravity model gemini-3.6-flash is incomplete; use gemini-3.6-flash-low, gemini-3.6-flash-medium, or gemini-3.6-flash-high",
            ));
        }
        let models = array(&c["models"]);
        if provider == "grok" && model.is_empty() {
            return Err(RpcError::new(
                "MODEL_NOT_ADVERTISED",
                "Choose an exact Grok Build model from cyberdeck_provider_capabilities",
            ));
        }
        let join = |a: &[Value]| a.iter().map(text).collect::<Vec<_>>().join(", ");
        if p.get("model").is_some() && !models.contains(&p["model"]) {
            let mut shown = join(&models[..models.len().min(12)]);
            if models.len() > 12 {
                shown += &format!(
                    " (and {} more; call cyberdeck_provider_capabilities for the full list)",
                    models.len() - 12
                );
            }
            return Err(RpcError::new(
                "MODEL_NOT_ADVERTISED",
                format!(
                    "{model} is not advertised for autonomous {provider} workers; use one of: {shown}"
                ),
            ));
        }
        let efforts = array(&c["efforts"]);
        if !effort.is_empty() && !efforts.contains(&p["effort"]) {
            let supported = if efforts.is_empty() {
                "no separate effort values".into()
            } else {
                join(efforts)
            };
            return Err(RpcError::new(
                "EFFORT_NOT_SUPPORTED",
                format!(
                    "{provider} does not support worker effort {effort}; supported: {supported}"
                ),
            ));
        }
        if let Some(mode) = p["approvalMode"].as_str()
            && !array(&c["approvalModes"]).contains(&p["approvalMode"])
        {
            return Err(RpcError::new(
                "APPROVAL_MODE_NOT_SUPPORTED",
                format!(
                    "{provider} does not support worker approval mode {mode}; supported: {}",
                    join(array(&c["approvalModes"]))
                ),
            ));
        }
        if !effort.is_empty() {
            if provider == "grok" && !c["modelEfforts"][model].is_array() {
                return Err(RpcError::new(
                    "EFFORT_NOT_SUPPORTED",
                    "Grok Build requires an effort range for this exact model",
                ));
            }
            if let Some(a) = c["modelEfforts"][model].as_array()
                && !a.contains(&p["effort"])
            {
                if a.is_empty() {
                    return Err(RpcError::new(
                        "EFFORT_NOT_SUPPORTED",
                        format!("{provider} model {model} supports no separate effort values"),
                    ));
                }
                return Err(RpcError::new(
                    "MODEL_EFFORT_MISMATCH",
                    format!(
                        "{provider} model {model} does not support effort {effort}; {model} supports: {}",
                        join(a)
                    ),
                ));
            }
            if provider != "grok"
                && let Some(s) = efforts
                    .iter()
                    .map(text)
                    .find(|s| model.ends_with(&format!("-{s}")))
                && s != effort
            {
                return Err(RpcError::new(
                    "MODEL_EFFORT_MISMATCH",
                    format!(
                        "{provider} model {model} names effort {s}, not {effort}; pass the matching effort or a slug for {effort}"
                    ),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
struct NoCommands;
#[cfg(test)]
impl CommandRunner for NoCommands {
    fn run(&self, _: CommandRequest<'_>) -> Result<String, providers::commands::CommandFailure> {
        Err("provider commands disabled in tests".to_owned().into())
    }
}

#[cfg(test)]
mod grok_tests;

#[test]
fn injected_model_probes_are_cached_and_isolated() {
    #[derive(Default)]
    struct Probes(Mutex<Vec<String>>);
    impl CommandRunner for Probes {
        fn run(
            &self,
            q: CommandRequest<'_>,
        ) -> Result<String, providers::commands::CommandFailure> {
            self.0
                .lock()
                .push(format!("{} {}", q.executable, q.args.join(" ")));
            match q.executable {
                "agent" => Ok("custom-model - Custom label\n".into()),
                "grok" => Ok("Default model: alpha\nAvailable models:\n  - default\n  * alpha (default)\n  - beta:1\n  - beta:1\n  - --unsafe\n  - label with prose\n".into()),
                "agy" => Ok("other-model\tOther label\n".into()),
                _ => Err("fixture unavailable".to_owned().into()),
            }
        }
    }
    let probes = Arc::new(Probes::default());
    let worker = Catalog {
        mock: Some(probes.clone()),
        ..Default::default()
    };
    let orc = Catalog {
        mock: Some(probes.clone()),
        ..Default::default()
    };
    let all = worker.all(false);
    assert!(Arc::ptr_eq(&all, &worker.all(false)));
    let claude = all.iter().find(|c| c["provider"] == "claude").unwrap();
    assert_eq!(claude["approvalModes"], json!(["auto"]));
    assert!(claude["notes"][0].as_str().unwrap().contains("read-only"));
    let cursor = all.iter().find(|c| c["provider"] == "cursor").unwrap();
    assert_eq!(cursor["source"], "provider-query");
    assert_eq!(cursor["models"], json!(["custom-model"]));
    let agy = all.iter().find(|c| c["provider"] == "antigravity").unwrap();
    assert_eq!(agy["models"], json!(["other-model"]));
    assert_eq!(agy["source"], "provider-query");
    assert!(agy.get("unsupportedSandboxes").is_none());
    assert_eq!(agy["approvalModes"], json!(["prompt"]));
    assert!(agy["notes"].as_array().unwrap().iter().any(|note| {
        note.as_str()
            .is_some_and(|s| s.contains("workspace-write") && s.contains("approvalMode prompt"))
    }));
    assert!(cursor.get("unsupportedSandboxes").is_none());
    assert_eq!(
        all.iter().find(|c| c["provider"] == "codex").unwrap()["source"],
        "fallback-catalog"
    );
    let grok = all.iter().find(|c| c["provider"] == "grok").unwrap();
    assert_eq!(grok["models"], json!(["alpha", "beta:1"]));
    assert_eq!(grok["approvalModes"], json!(["prompt"]));
    assert_eq!(grok["source"], "provider-query");
    let haiku = json!({"provider":"claude","model":"haiku","effort":"low","approvalMode":"auto"});
    orc.validate_peer(&haiku).expect("Haiku Low Fleet Orc");
    assert!(
        orc.validate_peer(&json!({"provider":"claude","model":"haiku","effort":"ultra"}))
            .is_err()
    );
    assert_eq!(orc.all(true).len(), 5);
    let request = json!({"provider":"grok","model":"alpha","approvalMode":"prompt"});
    assert!(worker.validate_worker(&request).is_ok());
    assert!(
        worker
            .validate_worker(&json!({"provider":"grok","model":"alpha","effort":"high"}))
            .is_err()
    );
    let mut captured = probes.0.lock().clone();
    captured.sort();
    assert_eq!(
        captured,
        [
            "agent models",
            "agent models",
            "agy models",
            "agy models",
            "codex debug models",
            "grok models",
            "grok models"
        ]
    );
    worker.cache.lock().as_mut().unwrap().0 = Instant::now() - Duration::from_secs(301);
    assert!(!Arc::ptr_eq(&all, &worker.all(false)));
    assert_eq!(probes.0.lock().len(), 11);
}
