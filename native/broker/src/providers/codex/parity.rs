use super::super::{
    antigravity::{self, workspace_trust::AntigravityWorkspaceTrust},
    fixture::*,
};
use super::{
    effective_instructions::*, native_session_identity::*,
    orchestrator_home::CodexOrchestratorHome, remote_bootstrap::*, remote_mcp_bridge::*,
    remote_mcp_launch::*, workspace_trust::CodexWorkspaceTrust,
};
use crate::jsjson;
use serde_json::{Value, json};
use std::{fs, os::unix::fs::symlink, sync::Arc, time::Duration};

#[test]
fn managed_home_migrates_exact_links_and_preserves_local_trust() {
    let f = Fixture::new();
    let src = f.root.join("codex");
    let home = CodexOrchestratorHome::new(&src).unwrap();
    let input = f.get("settings");
    for (name, body) in [
        ("auth.json", r#"{"fixture":true}"#),
        ("AGENTS.md", "instructions"),
        ("installation_id", "private"),
        ("config.toml", input["config"].as_str().unwrap()),
        ("hooks.json", input["hooks"].as_str().unwrap()),
    ] {
        seed(&src.join(name), body);
    }
    fs::create_dir(&home.directory).unwrap();
    for name in ["config.toml", "hooks.json"] {
        symlink(src.join(name), home.directory.join(name)).unwrap();
    }
    home.prepare().unwrap();
    f.tree("managed", &src);
    let change = f.get("refreshInputs");
    let dest = home.directory.join("config.toml");
    fs::write(
        &dest,
        fs::read_to_string(&dest).unwrap() + change["added"].as_str().unwrap(),
    )
    .unwrap();
    fs::write(src.join("config.toml"), change["changed"].as_str().unwrap()).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| home.prepare().unwrap());
        }
    });
    f.tree("refreshed", &src);
}

#[test]
fn refuses_nonowned_targets_and_hides_private_parse_errors() {
    let f = Fixture::new();
    let src = f.root.join("codex");
    let home = CodexOrchestratorHome::new(&src).unwrap();
    assert!(
        home.prepare()
            .unwrap_err()
            .message
            .contains("existing file-backed login")
    );
    seed(&src.join("auth.json"), "fixture");
    symlink(f.cwd(), &home.directory).unwrap();
    assert!(
        home.prepare()
            .unwrap_err()
            .message
            .contains("not an independent directory")
    );
    fs::remove_file(&home.directory).unwrap();
    seed(&home.directory.join("auth.json"), "independent");
    assert!(
        home.prepare()
            .unwrap_err()
            .message
            .contains("independent auth.json")
    );
    fs::remove_file(home.directory.join("auth.json")).unwrap();
    for name in ["config.toml", "hooks.json"] {
        seed(&home.directory.join(name), "independent");
        assert!(
            home.prepare()
                .unwrap_err()
                .message
                .contains(&format!("independent {name}"))
        );
        fs::remove_file(home.directory.join(name)).unwrap();
        seed(&src.join(name), "bad='FIXTURE_PRIVATE");
        let err = home.prepare().unwrap_err();
        assert_eq!(
            err.message,
            format!(
                "Invalid Codex settings at {}; check the file syntax",
                src.join(name).display()
            )
        );
        fs::remove_file(src.join(name)).unwrap();
    }
    seed(
        &src.join("config.toml"),
        "unsafe_integer = 9007199254740993",
    );
    assert!(
        home.prepare()
            .unwrap_err()
            .message
            .contains("Invalid Codex settings")
    );
}

#[tokio::test]
async fn exact_workspace_trust_and_antigravity_plans() {
    let f = Fixture::new();
    let root = f.root.join("trust");
    let config = root.join("config.toml");
    let settings = root.join("settings.json");
    let input = f.get("trustInputs");
    seed(&config, input["initial"].as_str().unwrap());
    seed(&settings, input["settings"].as_str().unwrap());
    let codex = CodexWorkspaceTrust::new(config.clone());
    let agy = antigravity::AntigravityProviderAdapter {
        source: f.source(),
        workspace_trust: Arc::new(AntigravityWorkspaceTrust::new(settings.clone())),
        mcp: None,
        state_directory: None,
        directory: None,
    };
    let s = &f.get("agy0")["session"];
    for _ in 0..2 {
        codex.trust(f.cwd()).unwrap();
        agy.prepare_launch(s).await.unwrap();
    }
    f.tree("trust", &root);
    let guest = f.get("guest");
    let path = f.root.join("guest/.codex/config.toml");
    CodexWorkspaceTrust::new(path.clone())
        .trust_with(
            std::path::Path::new(guest["guest"].as_str().unwrap()),
            |p| Ok(p.into()),
        )
        .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), guest["body"]);
    assert_eq!(
        std::os::unix::fs::MetadataExt::mode(&fs::metadata(path).unwrap()) & 0o777,
        guest["mode"]
    );
    let untrusted = format!(
        " [projects.'{}']\ntrust_level = 'untrusted'\n",
        f.cwd().display()
    );
    fs::write(&config, &untrusted).unwrap();
    codex.trust(f.cwd()).unwrap();
    assert_eq!(fs::read_to_string(config).unwrap(), untrusted);
    fs::write(settings, r#"{"trustedWorkspaces":[1]}"#).unwrap();
    assert_eq!(
        agy.prepare_launch(s).await.unwrap_err().code,
        Some("ANTIGRAVITY_TRUST_CONFIG_INVALID")
    );
    for i in 0..6 {
        let row = f.get(&format!("agy{i}"));
        compare(
            agy.build_launch_spec(&row["session"], Some(f.input("prompt"))),
            &row["plan"],
        );
    }
    let more = f.get("agyMore");
    assert_eq!(
        json!(antigravity::capabilities::ANTIGRAVITY_CAPABILITIES),
        more["capabilities"]
    );
    assert_eq!(
        agy.submit_input(f.input("prompt")),
        more["submit"].as_str().unwrap().as_bytes()
    );
    compare(agy.build_resume_spec(s), &more["resume"]);
    let job = f.get("jobantigravity");
    compare(
        antigravity::commands::build_headless_command(&job["job"], &f.source()),
        &job["plan"],
    );
}

#[test]
fn identity_launch_transforms_and_wire_bytes() {
    let f = Fixture::new();
    let actor = f.input("id");
    for row in f.rows.iter().filter(|r| r["name"] == "bind") {
        let options = BridgeOptions {
            session_id: actor.into(),
            mcp: Some(f.mcp()),
            ..Default::default()
        };
        let wire =
            bind_codex_thread_mcp(row["data"].as_str().unwrap(), &options, Some("inherited"))
                .unwrap();
        assert_eq!(wire, row["bound"].as_str().unwrap());
    }
    for kind in ["worker", "orchestrator"] {
        let row = f.get(&format!("codex{kind}"));
        let mut plan = row["original"].clone();
        let mut args = plan["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        apply_override(&mut args, actor, Some("inherited")).unwrap();
        if kind == "orchestrator" {
            let prefix =
                ["--import", "/fixture/tsx", "/fixture/remote-mcp-launch.ts"].map(String::from);
            args = launcher_args(&prefix, actor, Some(&f.mcp()), &args);
            plan["executable"] = f.mcp().node_path.into();
            let (mut opts, native) = parse_launcher(&args[3..], f.root.join("codex")).unwrap();
            let remote = launch_overrides(&mut opts, &native).unwrap();
            assert_eq!(native[remote], "unix://");
            assert_eq!(
                opts.developer_instructions.unwrap(),
                codex_developer_instructions(actor, Some("inherited"))
            );
        }
        plan["args"] = json!(args);
        assert_eq!(plan, row["prepared"]);
        assert_eq!(
            submit_input(f.input("prompt")),
            row["submit"].as_str().unwrap().as_bytes()
        );
        assert_eq!(
            submit_input(&format!("\x1b[200~{}\x1b[201~", f.input("prompt"))),
            submit_input(f.input("prompt"))
        );
    }
    let marker = codex_session_marker(actor);
    let other = "22222222-2222-4222-8222-222222222222";
    let text = format!("{marker}\r\n{marker}\n{}", codex_session_marker(other));
    assert_eq!(codex_developer_instructions(actor, Some(&text)), text);
    for role in ["user", "assistant", "developer"] {
        let record = json!({"type":"response_item","payload":{"role":role,"type":"message","content":[{"type":"input_text","text":text}]}});
        let claims = codex_session_claims(&jsjson::stringify(&record).unwrap());
        if role == "developer" {
            assert_eq!(claims, [actor, other]);
        } else {
            assert!(claims.is_empty());
        }
    }
    let mut args = vec!["resume".into(), "native".into()];
    for _ in 0..2 {
        apply_override(&mut args, actor, None).unwrap();
    }
    assert_eq!(args.len(), 4);
    assert_eq!(args[3], "native");
    let mut options = BridgeOptions::default();
    let args = [
        "--remote",
        "unix://",
        "--",
        "-c",
        "developer_instructions=false",
    ]
    .map(String::from);
    launch_overrides(&mut options, &args).unwrap();
    assert!(options.developer_instructions.is_none());
    assert!(launch_overrides(&mut options, &args[1..]).is_err());
}

#[tokio::test]
async fn native_reader_and_resistant_child() {
    let f = Fixture::new();
    let row = f.get("reader");
    let mut cmd = ReaderCommand {
        executable: "/bin/sh".into(),
        args: vec!["-c".into(), row["configReader"].as_str().unwrap().into()],
        ..Default::default()
    };
    let result = read_codex_developer_instructions(f.cwd(), &f.source(), &cmd)
        .await
        .unwrap();
    assert_eq!(result.as_deref(), row["result"].as_str());
    assert_eq!(
        fs::read_to_string(f.cwd().join("reader")).unwrap(),
        row["requests"]
    );
    cmd.args[1] =
        "trap '' TERM; read -r line; echo '{\"id\":1,\"error\":\"secret\"}'; while :; do :; done"
            .into();
    cmd.timeout = Duration::from_secs(2);
    let err = read_codex_developer_instructions(f.cwd(), &f.source(), &cmd)
        .await
        .unwrap_err();
    assert_eq!(err.code, Some("CODEX_CONFIG_UNAVAILABLE"));
    assert!(!err.message.contains("secret"));
}

#[tokio::test]
async fn correlated_bootstrap_revocation_and_races() {
    let f = Fixture::new();
    let id = f.input("id");
    let req = jsjson::stringify(&json!({"id":9,"method":"thread/start","params":{"cwd":f.cwd()}}))
        .unwrap();
    let reply = jsjson::stringify(
        &json!({"id":9,"result":{"thread":{"id":"native","cwd":f.cwd(),"turns":[]}}}),
    )
    .unwrap();
    let make = || CodexRemoteBootstrap::with_clock(f.root.clone(), id.into(), clock());
    let b = make();
    b.incoming(&reply).await.unwrap();
    assert!(read_bootstrap(&f.root, id).await.is_none());
    b.outgoing(&req).await.unwrap();
    b.incoming(&reply).await.unwrap();
    f.tree("bootstrap", &f.root.join("cyberdeck-bootstrap"));
    b.incoming(r#"{"method":"turn/started","params":{"threadId":"foreign"}}"#)
        .await
        .unwrap();
    assert_eq!(
        read_bootstrap(&f.root, id).await.unwrap()["nativeSessionId"],
        "native"
    );
    b.outgoing(r#"{"method":"turn/start"}"#).await.unwrap();
    b.incoming(&reply).await.unwrap();
    assert!(read_bootstrap(&f.root, id).await.is_none());
    for method in [
        "turn/started",
        "item/started",
        "error",
        "thread/compacted",
        "thread/status/changed",
    ] {
        let b = make();
        b.outgoing(&req).await.unwrap();
        b.incoming(
            &jsjson::stringify(&json!({"method":method,"params":{"status":{"type":"active"}}}))
                .unwrap(),
        )
        .await
        .unwrap();
        b.incoming(&reply).await.unwrap();
        assert!(read_bootstrap(&f.root, id).await.is_none());
    }
    let b = make();
    b.outgoing(&req).await.unwrap();
    tokio::try_join!(b.incoming(&reply), b.revoke()).unwrap();
    assert!(read_bootstrap(&f.root, id).await.is_none());
    assert!(bootstrap_path(&f.root, "../x").is_err());
    let path = bootstrap_path(&f.root, id).unwrap();
    let mut v: Value =
        json!({"actorSessionId":id,"nativeSessionId":"n","cwd":"/a","createdAt":clock().now()});
    v["extra"] = true.into();
    fs::write(path, jsjson::stringify(&v).unwrap()).unwrap();
    assert!(read_bootstrap(&f.root, id).await.is_none());
}
