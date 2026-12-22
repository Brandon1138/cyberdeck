//! Grok Build reports per-model reasoning levels at ACP initialization.
//! Do not create a conversation or issue a model turn during discovery.
use super::{CommandRequest, CommandRunner, Environment, HashSet, Value, json, valid};

const INPUT: &[u8] = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1,\"clientCapabilities\":{},\"clientInfo\":{\"name\":\"cyberdeck\",\"version\":\"1\"}}}\n";

pub(super) fn environment() -> Environment {
    let mut env: Environment = [
        "HOME",
        "PATH",
        "USER",
        "LANG",
        "LC_ALL",
        "TERM",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
    ]
    .into_iter()
    .filter_map(|key| Some((key.into(), std::env::var(key).ok()?)))
    .collect();
    for key in [
        "GROK_REMOTE_CONTROL",
        "GROK_CURSOR_HOOKS_ENABLED",
        "GROK_CLAUDE_HOOKS_ENABLED",
        "GROK_CURSOR_MCPS_ENABLED",
        "GROK_CLAUDE_MCPS_ENABLED",
    ] {
        env.insert(key.into(), "0".into());
    }
    env.insert("GROK_DISABLE_AUTOUPDATER".into(), "1".into());
    env
}

pub(super) fn initialize(runner: &dyn CommandRunner) -> Option<Vec<Value>> {
    let env = environment();
    let data = runner
        .run_with_input(
            CommandRequest {
                executable: "grok",
                args: &[
                    "--sandbox",
                    "read-only",
                    "--permission-mode",
                    "default",
                    "--no-memory",
                    "--no-subagents",
                    "agent",
                    "--no-leader",
                    "stdio",
                ],
                cwd: "/",
                env: Some(&env),
                timeout_ms: 5000,
                max_buffer: 8 * 1024 * 1024,
            },
            INPUT,
        )
        .ok()?;
    parse(&data)
}

fn parse(data: &str) -> Option<Vec<Value>> {
    let mut response = None;
    for line in data.lines().filter(|s| !s.trim().is_empty()) {
        let v: Value = serde_json::from_str(line).ok()?;
        if v["id"] != 1 {
            continue;
        }
        if response.is_some()
            || v["jsonrpc"] != "2.0"
            || v.get("error").is_some()
            || v["result"]["protocolVersion"] != 1
        {
            return None;
        }
        response = Some(v);
    }
    let frame = response?;
    let mut seen = HashSet::new();
    let mut models = vec![];
    for model in frame["result"]["_meta"]["modelState"]["availableModels"].as_array()? {
        let Some(id) = model["modelId"].as_str() else {
            continue;
        };
        if !valid(id) || matches!(id, "default" | "constructor" | "prototype") {
            continue;
        }
        if !seen.insert(id) {
            return None;
        }
        let mut efforts = vec![];
        let meta = &model["_meta"];
        if meta["supportsReasoningEffort"] == true
            && let Some(choices) = meta["reasoningEfforts"].as_array()
        {
            for option in choices {
                let value = &option["value"];
                if option["id"] == *value
                    && matches!(
                        value.as_str(),
                        Some("low" | "medium" | "high" | "xhigh" | "max" | "ultra" | "persistent")
                    )
                    && !efforts.contains(value)
                {
                    efforts.push(value.clone());
                }
            }
        }
        models.push(json!({"id":id,"efforts":efforts}));
    }
    (!models.is_empty()).then_some(models)
}

#[test]
fn effort_ranges_require_a_matched_response_and_an_exact_model() {
    let frame = json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"_meta":{"modelState":{
        "availableModels":[{"modelId":"default"},{"modelId":"--flag"},{"modelId":"plain"},
            {"modelId":"a","_meta":{"supportsReasoningEffort":true,"reasoningEfforts":[
              {"id":"high","value":"high"},{"id":"high","value":"high"},{"id":"xhigh","value":"medium"},{"id":"extra","value":"extra"}]}},
            {"modelId":"off","_meta":{"supportsReasoningEffort":false,"reasoningEfforts":[{"id":"high","value":"high"}]}}]
    }}}});
    assert_eq!(
        parse(&frame.to_string()).unwrap(),
        vec![
            json!({"id":"plain","efforts":[]}),
            json!({"id":"a","efforts":["high"]}),
            json!({"id":"off","efforts":[]})
        ]
    );
    assert!(parse(&format!("{frame}\n{frame}")).is_none());
    assert!(parse(r#"{"result":{"protocolVersion":1}}"#).is_none());
}
