use super::*;
use providers::commands::CommandFailure;

struct Grok;
impl CommandRunner for Grok {
    fn run(&self, req: CommandRequest<'_>) -> Result<String, CommandFailure> {
        assert_ne!(req.executable, "grok", "unnecessary plain listing");
        Err("other providers unavailable".to_string().into())
    }

    fn run_with_input(
        &self,
        req: CommandRequest<'_>,
        input: &[u8],
    ) -> Result<String, CommandFailure> {
        assert_eq!(req.executable, "grok");
        assert_eq!(req.args.last(), Some(&"stdio"));
        assert_eq!(req.cwd, "/");
        let env = req.env.unwrap();
        assert_eq!(env["GROK_REMOTE_CONTROL"], "0");
        assert!(!env.contains_key("GITHUB_TOKEN"));
        let init: Value = serde_json::from_slice(input).unwrap();
        assert_eq!(init["method"], "initialize");
        let models = json!([
            {"modelId": "plain"},
            {"modelId": "only-high", "_meta": {"supportsReasoningEffort": true,
              "reasoningEfforts": [{"id":"low", "value":"low"}]}},
            {"modelId": "other:1", "_meta": {"supportsReasoningEffort": true,
              "reasoningEfforts": [{"id":"high", "value":"high"}]}}
        ]);
        Ok(json!({"jsonrpc":"2.0", "id":init["id"], "result":{
            "protocolVersion":1,"_meta":{"modelState":{"availableModels":models}}
        }})
        .to_string())
    }
}

#[test]
fn workers_and_peers_use_the_exact_grok_model_and_native_default() {
    let worker = Catalog {
        mock: Some(Arc::new(Grok)),
        ..Default::default()
    };
    let orc = Catalog {
        mock: Some(Arc::new(Grok)),
        ..Default::default()
    };
    for (model, expected) in [
        ("plain", None),
        ("only-high", Some("low")),
        ("other:1", Some("high")),
    ] {
        for effort in [None, Some("low"), Some("high"), Some("xhigh")] {
            let mut query = json!({"provider":"grok", "model":model, "approvalMode":"prompt"});
            if let Some(level) = effort {
                query["effort"] = level.into();
            }
            let valid = effort.is_none() || effort == expected;
            assert_eq!(worker.validate_worker(&query).is_ok(), valid, "{query}");
            assert_eq!(orc.validate_peer(&query).is_ok(), valid, "{query}");
        }
    }
    for query in [
        json!({"provider":"grok"}),
        json!({"provider":"grok","model":"default"}),
    ] {
        assert!(worker.validate_worker(&query).is_err());
        assert!(orc.validate_peer(&query).is_err());
    }
}
