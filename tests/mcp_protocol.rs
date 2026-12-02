//! End-to-end MCP protocol tests: spawn the real binary and speak JSON-RPC over stdio.
//! Every stdout line must be valid JSON-RPC (stdout integrity).

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::mcp_client::Mcp;

#[tokio::test]
async fn initializes_and_lists_tools_with_sonic_pi_closed() {
    let dir = tempfile::tempdir().unwrap();
    let mut mcp = Mcp::spawn_sim(dir.path()).await;
    let init = mcp.initialize().await;
    assert_eq!(init["result"]["serverInfo"]["name"], "sonic-pi-mcp");
    assert!(
        init["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("live_loop")
    );

    let tools = mcp.request(1, "tools/list", json!({})).await;
    let tools = tools["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "audio_analyze",
            "composition_create",
            "composition_get",
            "composition_load",
            "composition_play",
            "composition_redo",
            "composition_save",
            "composition_stop",
            "composition_undo",
            "effect_apply",
            "get_documentation",
            "get_examples",
            "get_parameters",
            "list_catalog",
            "recording_start",
            "recording_status",
            "recording_stop",
            "section_transition",
            "sonic_pi_discover",
            "sonic_pi_doctor",
            "sonic_pi_logs",
            "sonic_pi_reconnect",
            "sonic_pi_run",
            "sonic_pi_status",
            "sonic_pi_stop",
            "sonic_pi_validate",
            "tempo_set",
            "track_add",
            "track_remove",
            "track_update"
        ]
    );
    for t in tools {
        // Portable schemas and complete metadata for every tool.
        let schema = t["inputSchema"].to_string();
        assert!(!schema.contains("$ref"), "{}: $ref in schema", t["name"]);
        assert!(
            !schema.contains("\"null\""),
            "{}: null type in schema: {schema}",
            t["name"]
        );
        assert!(
            !schema.contains("\"format\":\"double\""),
            "{}: non-standard format",
            t["name"]
        );
        assert!(t["title"].is_string(), "{}: no title", t["name"]);
        assert_eq!(t["annotations"]["openWorldHint"], false, "{}", t["name"]);
        assert!(t["description"].as_str().unwrap().len() > 40, "{t}");
        assert_eq!(t["inputSchema"]["type"], "object", "{t}");
    }
    let run = tools.iter().find(|t| t["name"] == "sonic_pi_run").unwrap();
    assert_eq!(run["inputSchema"]["required"], json!(["code"]));

    let status = mcp.call(2, "sonic_pi_status", json!({})).await;
    assert_eq!(status["result"]["isError"], false);
    assert_eq!(
        status["result"]["structuredContent"]["state"],
        "unavailable"
    );
    assert_eq!(
        status["result"]["structuredContent"]["last_error"]["code"],
        "SONIC_PI_NOT_RUNNING"
    );

    let run = mcp
        .call(3, "sonic_pi_run", json!({"code": "play 60"}))
        .await;
    assert_eq!(run["result"]["isError"], true);
    assert_eq!(
        run["result"]["structuredContent"]["error"]["code"],
        "SONIC_PI_NOT_RUNNING"
    );

    // Knowledge needs an installation (not a running Sonic Pi); here there is none.
    let synths = mcp
        .call(40, "list_catalog", json!({"kind": "synths"}))
        .await;
    assert_eq!(synths["result"]["isError"], true);
    assert_eq!(
        synths["result"]["structuredContent"]["error"]["code"],
        "KNOWLEDGE_UNAVAILABLE"
    );

    // No prompts: genre/style guidance belongs in applications built on top.
    assert!(
        init["result"]["capabilities"]["prompts"].is_null(),
        "{init}"
    );
    let prompts = mcp.request(41, "prompts/list", json!({})).await;
    assert!(prompts.get("error").is_some(), "{prompts}");
    let resources = mcp.request(42, "resources/list", json!({})).await;
    assert_eq!(
        resources["result"]["resources"][0]["uri"],
        "sonic-pi://guide/workflow"
    );

    let doctor = mcp.call(4, "sonic_pi_doctor", json!({})).await;
    let checks = doctor["result"]["structuredContent"]["checks"]
        .as_array()
        .unwrap();
    let mcp_check = checks
        .iter()
        .find(|c| c["name"] == "MCP transport operational")
        .unwrap();
    assert_eq!(mcp_check["status"], "pass");
    assert_eq!(doctor["result"]["structuredContent"]["ok"], false);
}

#[tokio::test]
async fn runs_code_against_simulated_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let sim = support::Sim::start_in(dir.path()).await;
    let mut mcp = Mcp::spawn_sim(dir.path()).await;
    mcp.initialize().await;

    let r = mcp
        .call(
            1,
            "sonic_pi_run",
            json!({"code": "live_loop :a do\n play 60\n sleep 1\nend"}),
        )
        .await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    assert_eq!(r["result"]["structuredContent"]["status"], "completed");
    assert_eq!(r["result"]["structuredContent"]["confirmed"], true);

    let r = mcp
        .call(
            2,
            "sonic_pi_run",
            json!({"code": "# SIM_RAISE\nplay :nope"}),
        )
        .await;
    assert_eq!(r["result"]["isError"], true);
    assert_eq!(
        r["result"]["structuredContent"]["error"]["code"],
        "RUBY_RUNTIME_ERROR"
    );

    let r = mcp.call(3, "sonic_pi_stop", json!({})).await;
    assert_eq!(r["result"]["structuredContent"]["confirmed"], true);

    let r = mcp.call(4, "sonic_pi_logs", json!({"limit": 5})).await;
    assert_eq!(
        r["result"]["structuredContent"]["entries"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let r = mcp
        .call(5, "sonic_pi_validate", json!({"code": "system('ls')"}))
        .await;
    assert_eq!(r["result"]["structuredContent"]["valid"], false);

    assert_eq!(sim.runs(), 2);
    assert_eq!(sim.stops(), 1);
}

#[tokio::test]
async fn invalid_requests_get_errors_and_server_survives() {
    let dir = tempfile::tempdir().unwrap();
    let mut mcp = Mcp::spawn_sim(dir.path()).await;
    mcp.initialize().await;

    let r = mcp.request(1, "no/such/method", json!({})).await;
    assert!(r["error"]["code"].is_i64(), "{r}");

    let r = mcp.call(2, "no_such_tool", json!({})).await;
    assert!(
        r.get("error").is_some() || r["result"]["isError"] == true,
        "{r}"
    );

    for (id, args) in [
        (3, json!({})),                           // missing code
        (4, json!({"code": 42})),                 // wrong type
        (5, json!({"code": "x", "bogus": true})), // unknown field
        (6, json!({"code": "x", "wait_seconds": -1})),
    ] {
        let r = mcp.call(id, "sonic_pi_run", args).await;
        assert_eq!(r["result"]["isError"], true, "{r}");
        assert_eq!(
            r["result"]["structuredContent"]["error"]["code"], "INVALID_INPUT",
            "{r}"
        );
    }

    let r = mcp.call(7, "sonic_pi_logs", json!({"limit": 100000})).await;
    assert_eq!(r["result"]["isError"], true);

    // Malformed JSON must not kill the server.
    mcp.send_raw("{this is not json").await;
    let r = mcp.request(8, "tools/list", json!({})).await;
    assert!(r["result"]["tools"].is_array(), "{r}");
}

#[tokio::test]
async fn concurrent_tool_calls_all_answered() {
    let dir = tempfile::tempdir().unwrap();
    let sim = support::Sim::start_in(dir.path()).await;
    let mut mcp = Mcp::spawn_sim(dir.path()).await;
    mcp.initialize().await;
    for id in 1..=12u64 {
        let tool = if id % 2 == 0 {
            "sonic_pi_run"
        } else {
            "sonic_pi_status"
        };
        mcp.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments": if id % 2 == 0 { json!({"code":"play 60"}) } else { json!({}) }}}))
            .await;
    }
    let mut seen = Vec::new();
    for _ in 1..=12 {
        let r = mcp.recv().await;
        assert_eq!(r["result"]["isError"], false, "{r}");
        seen.push(r["id"].as_u64().unwrap());
    }
    seen.sort_unstable();
    assert_eq!(seen, (1..=12).collect::<Vec<_>>());
    assert_eq!(sim.runs(), 6);
}

#[tokio::test]
async fn cancellation_and_graceful_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let _sim = support::Sim::start_in(dir.path()).await;
    let mut mcp = Mcp::spawn_sim(dir.path()).await;
    mcp.initialize().await;

    // A run that would wait 20 s, then cancelled by the client.
    mcp.send(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"sonic_pi_run","arguments":{"code":"# SIM_SLOW\nsleep 99","wait_seconds":20}}}))
        .await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    mcp.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1,"reason":"test"}})).await;

    // Server stays responsive.
    let r = mcp.request(2, "tools/list", json!({})).await;
    assert!(r["result"]["tools"].is_array());

    // Closing stdin shuts down cleanly.
    drop(mcp.stdin);
    let status = tokio::time::timeout(Duration::from_secs(5), mcp.child.wait())
        .await
        .expect("did not exit")
        .unwrap();
    assert!(status.success());

    // Logs went to stderr, never stdout.
    let mut stderr = String::new();
    tokio::io::AsyncReadExt::read_to_string(mcp.child.stderr.as_mut().unwrap(), &mut stderr)
        .await
        .unwrap();
    assert!(stderr.contains("sonic-pi-mcp serving on stdio"), "{stderr}");
    while let Ok(Some(line)) = mcp.stdout.next_line().await {
        assert!(
            serde_json::from_str::<Value>(&line).is_ok(),
            "stdout corrupted: {line}"
        );
    }
}

/// A fake Sonic Pi installation whose "bundled Ruby" prints the real-data fixture catalog.
#[cfg(unix)]
fn fake_installation(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let app = dir.join("Sonic Pi.app");
    let root = sonic_pi_mcp::config::Config::resources_root(&app);
    let bin = root.join("app/server/native/ruby/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(root.join("etc/examples/magician")).unwrap();
    std::fs::write(
        root.join("etc/examples/magician/acid.rb"),
        "# Acid Walk\nuse_bpm 120\n",
    )
    .unwrap();
    std::fs::write(root.join("VERSION"), "5.0.0\n").unwrap();
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/catalog.json");
    let script = format!(
        "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = \"-c\" ] && {{ /bin/cat >/dev/null; exit 0; }}; done\n/bin/cat '{}'\n",
        fixture.display()
    );
    let ruby = bin.join("ruby");
    std::fs::write(&ruby, script).unwrap();
    std::fs::set_permissions(&ruby, std::fs::Permissions::from_mode(0o755)).unwrap();
    app
}

#[cfg(unix)]
#[tokio::test]
async fn knowledge_tools_prompts_and_resources() {
    let dir = tempfile::tempdir().unwrap();
    let app = fake_installation(dir.path());
    let home = dir.path().display().to_string();
    let app = app.display().to_string();
    let mut mcp = Mcp::spawn(&[
        "serve",
        "--no-process-scan",
        "--sonic-pi-home",
        &home,
        "--sonic-pi-app",
        &app,
    ])
    .await;
    mcp.initialize().await;
    let c = |r: &Value| r["result"]["structuredContent"].clone();

    let r = c(&mcp.call(1, "list_catalog", json!({"kind": "synths"})).await);
    assert_eq!(r["sonic_pi_version"], "5.0.0");
    assert!(
        r["synths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["name"] == "tb303")
    );

    let r = c(&mcp
        .call(2, "get_parameters", json!({"name": ":tb303"}))
        .await);
    assert!(
        r["params"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "cutoff" && p["max"] == 130)
    );

    let r = mcp
        .call(3, "get_parameters", json!({"name": "tb-303"}))
        .await;
    assert_eq!(r["result"]["isError"], true);
    assert!(c(&r)["error"]["hint"].as_str().unwrap().contains("tb303"));

    assert_eq!(
        c(&mcp
            .call(4, "get_parameters", json!({"name": "reverb"}))
            .await)["name"],
        "reverb"
    );
    assert_eq!(
        c(&mcp
            .call(5, "get_documentation", json!({"name": "live_loop"}))
            .await)["kind"],
        "function"
    );
    assert_eq!(
        c(&mcp
            .call(6, "get_documentation", json!({"name": "loop_amen"}))
            .await)["kind"],
        "sample"
    );
    assert_eq!(
        c(&mcp
            .call(
                7,
                "list_catalog",
                json!({"kind": "samples", "group": "loop"})
            )
            .await)["groups"][0]["name"],
        "loop"
    );
    assert!(
        c(&mcp.call(8, "list_catalog", json!({"kind": "scales"})).await)["scales"]["minor_pentatonic"].is_array()
    );
    assert!(
        c(&mcp.call(9, "list_catalog", json!({"kind": "chords"})).await)["chords"]["m7"].is_array()
    );
    assert_eq!(
        c(&mcp
            .call(10, "list_catalog", json!({"kind": "effects"}))
            .await)["count"],
        3
    );
    assert_eq!(
        c(&mcp.call(11, "get_examples", json!({})).await)["examples"][0]["id"],
        "magician/acid"
    );
    assert!(
        c(&mcp.call(12, "get_examples", json!({"name": "acid"})).await)["code"]
            .as_str()
            .unwrap()
            .contains("use_bpm")
    );

    // validate now knows the installed names.
    let v = c(&mcp
        .call(
            13,
            "sonic_pi_validate",
            json!({"code": "use_synth :tb_303\nscale = scale(:c, :major)\nplay 60"}),
        )
        .await);
    assert_eq!(v["valid"], false);
    assert_eq!(v["names_checked"], true);
    let kinds: Vec<&str> = v["knowledge_findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["unknown_synth", "reserved_variable_name"]);

    let list = mcp.request(15, "resources/list", json!({})).await;
    let uris: Vec<String> = list["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap().to_string())
        .collect();
    assert!(uris.contains(&"sonic-pi://reference/synths".to_string()));
    assert!(uris.contains(&"sonic-pi://examples/magician/acid".to_string()));
    let r = mcp
        .request(
            16,
            "resources/read",
            json!({"uri": "sonic-pi://reference/synths"}),
        )
        .await;
    assert!(
        r["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains(":tb303")
    );
    let r = mcp
        .request(
            17,
            "resources/read",
            json!({"uri": "sonic-pi://examples/../../etc/passwd"}),
        )
        .await;
    assert!(r.get("error").is_some(), "{r}");
}

#[tokio::test]
async fn cancelled_composition_edit_still_completes_and_model_stays_in_sync() {
    let dir = tempfile::tempdir().unwrap();
    let sim = support::Sim::start_in(dir.path()).await;
    let mut mcp = Mcp::spawn_sim(dir.path()).await;
    mcp.initialize().await;
    let ok = |r: &Value| assert_eq!(r["result"]["isError"], false, "{r}");
    ok(&mcp
        .call(1, "composition_create", json!({"name": "c", "bpm": 120}))
        .await);
    ok(&mcp
        .call(
            2,
            "track_add",
            json!({"name": "kick", "body": "play 36\nsleep 1"}),
        )
        .await);
    ok(&mcp.call(3, "composition_play", json!({})).await);

    // A slow edit (acks 300 ms late) cancelled by the client right after it is sent.
    mcp.send(json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": {"name": "track_add", "arguments": {"name": "hat", "body": "# SIM_DELAY\nplay 80\nsleep 0.5"}}}))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    mcp.send(
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": {"requestId": 4, "reason": "user pressed Esc"}}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;

    mcp.send(json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
        "params": {"name": "composition_get", "arguments": {}}}))
        .await;
    let r = loop {
        let r = mcp.recv().await;
        if r["id"] == 5 {
            break r;
        }
    };
    let view = &r["result"]["structuredContent"];
    let names: Vec<_> = view["tracks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].clone())
        .collect();
    assert!(
        names.contains(&json!("hat")),
        "the edit completed despite the cancel: {view}"
    );
    assert_eq!(view["sync"], "in_sync", "{view}");
    assert!(sim.codes().iter().any(|c| c.contains(":c__hat")));
}
