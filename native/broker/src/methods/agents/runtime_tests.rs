use super::live::*;
use crate::{
    lifecycle::Startup,
    paths::AppPaths,
    protocol::{ClientFrame, RequestFrame, ServerFrame},
    runtime::contract::{
        LaunchPlan, ProviderLaunchSpec, ProviderSessionAdapter, Result as RuntimeResult,
    },
    server::{Connection, ShutdownReason},
};
use serde_json::value::RawValue;
use std::{fs, path::Path, time::Duration};

struct Shell;
impl ProviderSessionAdapter for Shell {
    fn id(&self) -> &str {
        "claude"
    }
    fn build_launch_spec(&self, r: &Value, _: Option<&str>) -> RuntimeResult<LaunchPlan> {
        let cwd = text(&r["cwd"]);
        let dir = Path::new(cwd)
            .join("projects")
            .join(store::transcript_lines::claude_project_slug(cwd));
        fs::create_dir_all(&dir)?;
        let mut launch = ProviderLaunchSpec {
            executable: "/bin/sh".into(),
            cwd: cwd.into(),
            args: vec![
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/rt-session-core.sh"
                )
                .into(),
            ],
            ..Default::default()
        };
        launch.env.insert(
            "TRANSCRIPT".into(),
            dir.join(format!("{}.jsonl", text(&r["id"])))
                .to_string_lossy()
                .into(),
        );
        Ok(LaunchPlan {
            launch,
            files: vec![],
        })
    }
    fn build_resume_spec(&self, r: &Value) -> RuntimeResult<LaunchPlan> {
        self.build_launch_spec(r, None)
    }
}

async fn call(reg: &MethodRegistry, method: &str, p: Value) -> MethodResult {
    let (connection, _rx) = Connection::new();
    let input = ClientFrame::Request(RequestFrame {
        id: 1,
        method: method.into(),
        params: RawValue::from_string(jsjson::stringify(&p).unwrap()).unwrap(),
    });
    match reg.dispatch(&connection, input).await {
        ServerFrame::Response { outcome, .. } => outcome,
        _ => panic!("expected response"),
    }
}
async fn rpc_call(reg: &MethodRegistry, method: &str, p: Value) -> Value {
    tokio::time::timeout(Duration::from_secs(18), call(reg, method, p))
        .await
        .unwrap_or_else(|_| panic!("timeout {method}"))
        .unwrap_or_else(|e| panic!("{method} {e:?}"))
}
fn paths(root: &Path) -> AppPaths {
    AppPaths {
        app_state_directory: root.into(),
        broker_socket_path: root.join("unused"),
    }
}
async fn startup(root: &Path) -> Startup {
    let paths = paths(root);
    let s = tokio::task::spawn_blocking(move || Startup::recover(paths))
        .await
        .unwrap()
        .unwrap();
    s.methods
        .runtime()
        .unwrap()
        .register_adapter(Arc::new(Shell));
    s
}
async fn shutdown(s: Startup) {
    tokio::task::spawn_blocking(move || s.shutdown(ShutdownReason::Request))
        .await
        .unwrap()
        .unwrap();
}
async fn settled(reg: &MethodRegistry, id: &str) {
    let core = reg.sessions().unwrap();
    let live = core.registry();
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if String::from_utf8_lossy(&live.snapshot(id).unwrap()).contains("shift+tab") {
                live.ready_for_instruction(id).await.unwrap();
                if core.worker_truth(id).unwrap()["completedTurns"] == 1 {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}
async fn primary(reg: &MethodRegistry, root: &Path) -> String {
    let a = rpc_call(
        reg,
        "orchestrator.ensure",
        json!({"provider":"claude","model":"sonnet","cwd":root}),
    )
    .await;
    assert_eq!(a["created"], true);
    let id = text(&a["session"]["id"]);
    settled(reg, id).await;
    let existing = rpc_call(reg, "orchestrator.get", json!({"cwd":root})).await;
    assert_eq!(existing["session"]["id"], id);
    assert_eq!(existing["created"], false);
    id.into()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn launch_lease_settlement_event_checkpoint_and_stop() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut s = startup(root).await;
    let mut opts =
        crate::runtime::exec::RuntimeOptions::new(root.into(), json!({}), Arc::new(|_| None));
    opts.bind_worker_reports(&mut s.methods);
    let reg = &s.methods;
    let actor = primary(reg, root).await;
    let w=rpc_call(reg,"agent.worker.start",json!({"actorSessionId":actor,"provider":"claude","model":"sonnet","prompt":"Return a fixture answer","cwd":root})).await;
    let id = text(&w["sessionId"]);
    assert_eq!(w["completionTarget"], 1);
    let log = root.join("orchestration/worker-coordination-v1.jsonl");
    let rows = fs::read_to_string(&log).unwrap();
    assert!(rows.contains(&format!("worker:register:{id}")) && rows.contains("tokenHash"));
    assert!(!jsjson::stringify(&w).unwrap().contains("leaseToken"));
    settled(reg, id).await;
    let core = reg.sessions().unwrap();
    assert_eq!(core.worker_capacity()["activeWorkers"], 1);
    assert_eq!(core.tree(&actor).unwrap()[1]["id"], id);
    assert_eq!(core.tree_progress(&actor).unwrap()["childCount"], 1);
    assert!(core.scout_decision_card(id).unwrap().is_none());
    let input =
        json!({"workerId":id,"eventId":"stable","summary":"fixture progress","kind":"PROGRESS"});
    let ack = rpc_call(reg, "worker.event.submit", input.clone()).await;
    assert_eq!(ack["code"], "accepted", "{ack}");
    let replay = opts.submit.unwrap()(input).await.unwrap();
    assert_ne!(replay["code"], "accepted", "{replay}");
    let events = rpc_call(
        reg,
        "agent.worker.events",
        json!({"actorSessionId":actor,"workerId":id}),
    )
    .await;
    assert!(
        jsjson::stringify(&events)
            .unwrap()
            .contains("fixture progress"),
        "{events}"
    );
    // The provider stays alive after its first reply. A historical projection
    // must not synthesize a clean exit for either view or for the event feed.
    let observed = core.worker_truth(id).unwrap();
    assert_eq!(observed["terminal"], false);
    for view in ["status", "full"] {
        let list = rpc_call(
            reg,
            "agent.thread.list",
            json!({"actorSessionId": actor, "view": view}),
        )
        .await;
        let row = list["threads"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap();
        assert_eq!(row["executionState"], "active");
        assert_eq!(row["truth"], observed, "{view}");
    }
    assert_eq!(events["state"][0]["truth"], observed);
    let notifications = rpc_call(
        reg,
        "agent.notifications.read",
        json!({"actorSessionId":actor}),
    )
    .await;
    assert!(
        jsjson::stringify(&notifications)
            .unwrap()
            .contains(&format!("settled:{id}:1")),
        "{notifications}"
    );
    let wait = rpc_call(
        reg,
        "agent.worker.wait",
        json!({"actorSessionId":actor,"targets":[{"sessionId":id}],"timeoutSeconds":1}),
    )
    .await;
    assert!(
        jsjson::stringify(&wait)
            .unwrap()
            .contains("Local fixture answer"),
        "{wait}"
    );
    let message = json!({"actorSessionId":actor,"targetSessionId":id,"message":"Second fixture instruction","messageId":uuid()});
    let mut rendered = rpc_call(reg, "agent.thread.enqueue", message.clone()).await;
    // The durable acceptance can precede completion reconciliation. No
    // extra flush or simulated input should be required for live delivery.
    let mut mailbox = store::InstructionStore::new(root);
    for _ in 0..250 {
        if rendered["status"] == "rendered" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        rendered = mailbox.get(text(&rendered["id"])).unwrap().unwrap();
    }
    assert_eq!(rendered["expectedTurn"], 2, "{rendered}");
    assert_eq!(rendered["status"], "rendered", "{rendered}");
    let duplicate = rpc_call(reg, "agent.thread.enqueue", message).await;
    assert_eq!(rendered["id"], duplicate["id"]);
    let checkpoint = json!({"actorSessionId":actor,"workerId":id,"correlationId":"test","focus":"remaining work"});
    let first = rpc_call(reg, "worker.checkpoint.request", checkpoint.clone()).await;
    let second = rpc_call(reg, "worker.checkpoint.request", checkpoint).await;
    assert_eq!(first, second);
    let force=rpc_call(reg,"agent.worker.control",json!({"actorSessionId":actor,"workerId":id,"action":"stop","mode":"force","reason":"test"})).await;
    assert_eq!(force["code"], "APPROVAL_REQUIRED", "{force}");
    let stop = rpc_call(
        reg,
        "agent.worker.control",
        json!({"actorSessionId":actor,"workerId":id,"action":"stop","reason":"test"}),
    )
    .await;
    assert!(
        matches!(text(&stop["code"]), "STOPPED" | "STOP_REQUESTED"),
        "{stop}"
    );
    shutdown(s).await;
    assert!(fs::read_to_string(log).unwrap().contains("disconnected"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn approved_peer_has_one_durable_brief() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let s = startup(root).await;
    let reg = &s.methods;
    let actor = primary(reg, root).await;
    let mut p = json!({"actorSessionId":actor,"cwd":root,"provider":"claude","model":"sonnet","reason":"test"});
    let create = "agent.orchestrator.create";
    let denied = rpc_call(reg, create, p.clone()).await;
    assert_eq!(denied["outcome"], "APPROVAL_REQUIRED", "{denied}");
    p["approval"] =
        json!({"kind":"per-create","channel":"terminal","quote":"Please create one peer."});
    p["mutationId"] = uuid().into();
    p["brief"] = "Review the fixture".into();
    let first = rpc_call(reg, create, p.clone()).await;
    assert_eq!(first["outcome"], "CREATED", "{first}");
    let peer = text(&first["sessionId"]);
    settled(reg, peer).await;
    let again = rpc_call(reg, create, p).await;
    assert_eq!(again["sessionId"], peer, "{again}");
    assert_eq!(reg.feed.as_ref().unwrap().mailbox(peer).unwrap().len(), 1);
    let query = json!({"actorSessionId":actor,"targetSessionId":peer,"expectedGeneration":1,"reason":"test"});
    let inspection = rpc_call(reg, "agent.orchestrator.inspect", query.clone()).await;
    assert_eq!(inspection["target"]["processOwnedByBroker"], true);
    let refuse = rpc_call(reg, "agent.orchestrator.stop", query).await;
    assert_eq!(refuse["outcome"], "APPROVAL_REQUIRED", "{refuse}");
    shutdown(s).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_and_catalog() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = paths(tmp.path());
    let shadow = MethodRegistry::for_state_mode(&paths, None, false).unwrap();
    assert_eq!(
        call(&shadow, "worker.capabilities", json!({}))
            .await
            .unwrap_err()
            .code,
        "METHOD_NOT_FOUND"
    );
    let s = startup(tmp.path()).await;
    let reg = &s.methods;
    let all = rpc_call(reg, "worker.capabilities", json!({})).await;
    assert_eq!(array(&all).len(), 5);
    assert!(
        array(&all)
            .iter()
            .all(|e| e["source"] == "fallback-catalog" && e["fallbackReason"].is_string())
    );
    assert_eq!(all, rpc_call(reg, "worker.capabilities", json!({})).await);
    // The optional filter is validated at the RPC boundary, before the
    // catalog runs. An unfiltered list alone cannot catch a stale enum.
    for entry in array(&all) {
        let query = json!({"provider":entry["provider"]});
        let single = rpc_call(reg, "worker.capabilities", query).await;
        assert_eq!(single, json!([entry]));
    }
    assert_eq!(
        call(reg, "worker.capabilities", json!({"provider":"unknown"}))
            .await
            .unwrap_err()
            .code,
        "INVALID_REQUEST"
    );
    let peers = rpc_call(reg, "orchestrator.capabilities", json!({})).await;
    assert_eq!(array(&peers).len(), 5);
    assert_eq!(peers[4]["provider"], "grok");
    assert_eq!(peers[0]["provider"], "codex");
    assert_eq!(peers[1]["provider"], "claude");
    assert_eq!(peers[1]["source"], "fallback-catalog");
    assert_eq!(peers[1]["approvalModes"], json!(["auto"]));
    assert!(array(&peers[1]["models"]).contains(&json!("haiku")));
    assert_eq!(peers[2]["provider"], "cursor");
    assert_eq!(peers[3]["provider"], "antigravity");
    shutdown(s).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn operator_haiku_low_receipt_matches_501_fleet_policy() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let s = startup(root).await;
    let reg = &s.methods;
    let actor = primary(reg, root).await;
    let request = json!({
        "provider":"claude","model":"haiku","effort":"low","cwd":root,
        "projectRoot":null,"scope":"fleet","approvalMode":"auto"
    });
    let receipt = rpc_call(reg, "orchestrator.create", request).await;
    let row = &receipt["session"];
    let binding = &receipt["binding"];
    assert_eq!(receipt["created"], true);
    assert_ne!(row["id"], actor);
    assert_eq!(row["generation"], 1);
    assert_eq!(row["approvalMode"], "auto");
    assert_eq!(row["sandbox"], "workspace-write");
    assert_eq!(row["model"], "haiku");
    assert_eq!(row["effort"], "low");
    assert_eq!(binding["kind"], "peer");
    assert_eq!(binding["sessionId"], row["id"]);
    assert_eq!(binding["grant"]["subjectSessionId"], row["id"]);
    assert_eq!(binding["scope"]["kind"], "fleet");
    assert!(binding.get("createdBy").is_none());
    settled(reg, text(&row["id"])).await;
    shutdown(s).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn operator_peer_preserves_primary_binding() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let s = startup(root).await;
    let reg = &s.methods;
    let actor = primary(reg, root).await;
    let req = json!({"provider":"claude","model":"sonnet","cwd":root});
    let peer = rpc_call(reg, "orchestrator.create", req.clone()).await;
    assert_eq!(peer["binding"]["kind"], "peer");
    let id = text(&peer["session"]["id"]);
    assert_ne!(id, actor);
    settled(reg, id).await;
    let again = rpc_call(reg, "orchestrator.ensure", req).await;
    assert_eq!(again["session"]["id"], actor);
    assert_eq!(again["created"], false);
    assert_eq!(
        reg.sessions().unwrap().stop_tree(id).await.unwrap()["total"],
        1
    );
    shutdown(s).await;
}

#[test]
fn modal_labels_evidence_and_fingerprints() {
    let fixture = jsjson::parse(include_str!(
        "../../../tests/oracles/rt-agents/expected.json"
    ))
    .unwrap();
    for case in array(&fixture["modals"]) {
        let got = super::descriptor::descriptor(text(&case["provider"]), text(&case["tail"]));
        assert_eq!(got, case["expected"]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn start_many_keeps_order_and_stops_a_silent_budgeted_worker() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let s = startup(root).await;
    let reg = &s.methods;
    let actor = primary(reg, root).await;
    let result=rpc_call(reg,"agent.worker.startMany",json!({"actorSessionId":actor,"workers":[
        {"cwd":root,"provider":"claude","model":"invalid","prompt":"Refused first"},
        {"cwd":root,"provider":"claude","model":"sonnet","prompt":"Silent worker","budget":{"resource":"session","allocation":{"unit":"wall-clock-ms","amount":2300},"policy":{"softLimitRatio":0.45}}}
    ]})).await;
    assert_eq!(result[0]["ok"], false, "{result}");
    assert_eq!(result[1]["ok"], true, "{result}");
    let id = text(&result[1]["sessionId"]);
    let core = reg.sessions().unwrap();
    let path = root.join("orchestration/worker-coordination-v1.jsonl");
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            if !core.get(id).unwrap()["exitCode"].is_null()
                && fs::read_to_string(&path)
                    .unwrap()
                    .contains("hard-stop-requested")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .unwrap();
    let log = fs::read_to_string(path).unwrap();
    assert!(log.contains("soft-notified"));
    assert_eq!(
        reg.feed
            .as_ref()
            .unwrap()
            .mailbox(id)
            .unwrap()
            .iter()
            .filter(|r| text(&r["message"]).contains("soft limit"))
            .count(),
        1
    );
    shutdown(s).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_launch_and_orchestrator_scope_cannot_widen() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let s = startup(root).await;
    let reg = &s.methods;
    let existing = rpc_call(
        reg,
        "orchestrator.ensure",
        json!({"provider":"claude","model":"sonnet","cwd":root,"scope":"workspace"}),
    )
    .await;
    let actor = text(&existing["session"]["id"]);
    let launch = json!({"actorSessionId":actor,"provider":"claude","cwd":root.join("other"),"prompt":"test"});
    assert_eq!(
        call(reg, "agent.worker.start", launch)
            .await
            .unwrap_err()
            .code,
        "CAPABILITY_DENIED"
    );
    let p = json!({"actorSessionId":actor,"provider":"claude","model":"sonnet","cwd":root,"reason":"test","approval":{"kind":"per-create","quote":"allow one","channel":"terminal"}});
    assert_eq!(
        rpc_call(reg, "agent.orchestrator.create", p).await["code"],
        "SCOPE_WIDENS"
    );
    let query = json!({"actorSessionId":actor,"targetSessionId":actor,"expectedGeneration":1,"reason":"test"});
    assert_eq!(
        rpc_call(reg, "agent.orchestrator.forceStop", query).await["outcome"],
        "DENIED"
    );
    shutdown(s).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_egress_ledger_matches_typescript() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join("nested")).unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap()
            .success()
    );
    let s = startup(tmp.path()).await;
    assert!(
        call(
            &s.methods,
            "scout.egress",
            json!({"root":repo.join("nested"),"enabled":true})
        )
        .await
        .is_err()
    );
    for enable in [true, true, false, false] {
        let result = rpc_call(
            &s.methods,
            "scout.egress",
            json!({"root":repo,"enabled":enable}),
        )
        .await;
        assert_eq!(result["enabled"], enable);
        assert_eq!(result.get("grant").is_some(), enable);
    }
    let path = tmp.path().join("orchestration/scout-egress-grants.jsonl");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let mut normalized = String::new();
    for line in fs::read_to_string(path).unwrap().lines() {
        let mut row = jsjson::parse(line).unwrap();
        assert_eq!(jsjson::stringify(&row).unwrap(), line);
        assert_eq!(
            row["root"],
            repo.canonicalize().unwrap().to_string_lossy().as_ref()
        );
        row["root"] = "/fixture/repo".into();
        row["eventId"] = "11111111-1111-4111-8111-111111111111".into();
        row["occurredAt"] = "2026-12-16T00:00:00.000Z".into();
        normalized.push_str(&jsjson::stringify(&row).unwrap());
        normalized.push('\n');
    }
    assert_eq!(
        normalized,
        include_str!("../../../tests/oracles/rt-agents/egress.jsonl")
    );
    shutdown(s).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn live_descriptor_rejects_stale_and_per_action_approval() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let s = startup(root).await;
    let reg = &s.methods;
    let actor = primary(reg, root).await;
    let peer = rpc_call(
        reg,
        "orchestrator.create",
        json!({"provider":"claude","model":"sonnet","cwd":root}),
    )
    .await;
    let id = text(&peer["session"]["id"]);
    settled(reg, id).await;
    let core = reg.sessions().unwrap();
    let target = core.registry().session(id).unwrap();
    let descriptor = {
        let mut r = target.lock();
        r.replay.reset("Do you want to proceed?");
        r.composer.modal_open = true;
        super::descriptor::describe(&r).unwrap()
    };
    assert_eq!(descriptor["kind"], "permission-approval");
    let mut request = json!({"actorSessionId":actor,"targetSessionId":id,"answer":"approve","reason":"test","fingerprint":"mismatched"});
    let name = "agent.orchestrator.answerModal";
    let stale = rpc_call(reg, name, request.clone()).await;
    assert_eq!(stale["code"], "MODAL_MISMATCH", "{stale}");
    request["fingerprint"] = descriptor["fingerprint"].clone();
    let denied = rpc_call(reg, name, request).await;
    assert_eq!(denied["code"], "MODAL_POLICY_DENIED", "{denied}");
    shutdown(s).await;
}
#[test]
fn antigravity_file_decisions_use_the_current_menu_even_after_login_noise() {
    use super::descriptor::descriptor;
    use crate::runtime::input::modal_answer_key_sequence;
    use crate::runtime::terminal::{ProviderTerminalActivity, provider_terminal_activity};
    let tail = "Authentication required\nFile access\nRead: /tmp/MCP/fixture.txt\nAllow access to this file?\n> 1. Yes, allow access\n  2. No, deny access\n\n  ↑/↓ Navigate\nesc to cancel auto · Gemini Neon · high\n auto · Gemini Neon · high · ⚑ 1 needs you · alt+[ agents\n";
    let edit = tail
        .replace("File access\nRead:", "Edit file")
        .replace("Allow access to this file?", "Accept this file edit?")
        .replace("allow access", "accept this change")
        .replace("deny access", "reject this change")
        .replace("Navigate", "Navigate · f full diff");
    for frame in [tail, &edit] {
        let d = descriptor("antigravity", frame);
        assert_eq!(d["kind"], "permission-approval", "{d}");
        assert_eq!(d["answers"][0]["id"], "approve");
        assert_eq!(d["answers"][1]["id"], "deny");
        assert_eq!(
            provider_terminal_activity("antigravity", frame),
            ProviderTerminalActivity::NeedsInput
        );
        assert_ne!(
            d["fingerprint"],
            descriptor("antigravity", &frame.replace("fixture", "another"))["fingerprint"]
        );
        for stale in [
            frame.to_owned() + "? for shortcuts\n",
            frame.replace("> 1.", "1."),
            frame.replace("Yes,", "Always,"),
        ] {
            assert_ne!(
                descriptor("antigravity", &stale)["kind"],
                "permission-approval"
            );
        }
    }
    for (label, keys) in [("approve", "\r"), ("deny", "\x1b[B\r")] {
        assert_eq!(
            modal_answer_key_sequence("antigravity", "permission-approval", label)
                .unwrap()
                .as_ref(),
            keys.as_bytes()
        );
    }
}
#[test]
fn grok_permission_keys_and_instruction_frames_are_disjoint() {
    use super::descriptor::descriptor;
    use crate::runtime::input::{encode_prompt, modal_answer_key_sequence};
    let tail = "Grok Build working\nGrok Build approval 6102011c-3559-4712-9aa4-68a88c4fd5de\n  Read README\n1. Allow once    2. Deny\nGrok Build permission\n";
    let d = descriptor("grok", tail);
    assert_eq!(d["kind"], "permission-approval", "{d}");
    assert_eq!(d["answers"][0]["id"], "approve", "{d}");
    assert_eq!(d["answers"][1]["id"], "deny", "{d}");
    for (label, keys) in [("approve", "1\r"), ("deny", "2\r")] {
        assert_eq!(
            modal_answer_key_sequence("grok", "permission-approval", label)
                .unwrap()
                .as_ref(),
            keys.as_bytes()
        );
    }
    assert!(modal_answer_key_sequence("grok", "permission-approval", "always").is_none());
    assert_eq!(encode_prompt("grok", "1").as_ref(), b"CD1 MQ==\r");
    let multiline = encode_prompt("grok", "1\n2\r🧭");
    assert_eq!(multiline.iter().filter(|b| **b == b'\r').count(), 1);
    assert!(!multiline.contains(&b'\n'));
}
