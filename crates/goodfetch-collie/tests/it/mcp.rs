//! Integration tests for `goodfetch-collie mcp` over stdio (ADR 0070, ticket
//! #1359): verifies `initialize` server identity and instructions, strict
//! JSON-RPC stdout framing under `trace` logging (`StrictStdout`), real tool
//! calls returning `structuredContent` + JSON text, and typed Error codes
//! returned with `isError: true`, CLI's `CommandError` and `fix` first.
#![expect(
    clippy::disallowed_methods,
    reason = "integration test spawns the Collie binary and writes its temp config file"
)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::Stdio;
use std::time::Duration;

use goodfetch_test_support::{MESSAGE_DEADLINE, StrictStdout, TestEnv, Tool, record_command};
use rmcp::ServiceExt as _;
use rmcp::model::CallToolRequestParams;
use rmcp::transport::TokioChildProcess;
use rstest::rstest;
use serde_json::{Map, Value, json};

use crate::COLLIE;

/// Covers: `story:11-222`, `story:11-229`, `command:mcp`
#[test]
fn mcp_stdio_strict_stdout_serves_tools_and_error_result_under_trace_logging() {
    let env = TestEnv::new();
    // Turn logging up to `trace` via user config so any stray log line on
    // stdout fails `StrictStdout` (ADR 0070).
    let config_dir = env.home().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("config.toml"), "[log]\nlevel = \"trace\"\n").unwrap();

    let mut command = std::process::Command::new(COLLIE);
    command
        .env_clear()
        .envs(env.env_os())
        .args(["mcp", "--attached"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let process = env.spawn(&mut command).unwrap();
    let mut stdout = StrictStdout::of(&process)
        .unwrap()
        .within(Duration::from_secs(15));
    let mut stdin = process.child().stdin.take().unwrap();

    let send = |stdin: &mut std::process::ChildStdin, value: &Value| {
        let mut bytes = serde_json::to_vec(value).unwrap();
        bytes.push(b'\n');
        stdin.write_all(&bytes).unwrap();
        stdin.flush().unwrap();
    };

    // 1. initialize
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "strict-stdout-test", "version": "1.0.0" }
            }
        }),
    );
    let init = stdout
        .try_next()
        .expect("strict JSON-RPC line on stdout")
        .expect("initialize reply");
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["serverInfo"]["name"], "goodfetch-collie");
    let instructions = init["result"]["instructions"]
        .as_str()
        .expect("instructions present");
    assert!(instructions.contains("browser"));

    // 2. notifications/initialized
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    );

    // 3. tools/list
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }),
    );
    let listed = stdout
        .try_next()
        .expect("strict JSON-RPC line on stdout")
        .expect("tools/list reply");
    assert_eq!(listed["id"], 2);
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert!(
        tools.iter().any(|tool| tool["name"] == "run_start"),
        "browser profile includes run_start"
    );

    // 4. Call run_start -> succeeds with structuredContent + JSON text
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "run_start",
                "arguments": {}
            }
        }),
    );
    let started = stdout
        .try_next()
        .expect("strict JSON-RPC line on stdout")
        .expect("run_start reply");
    assert_eq!(started["id"], 3);
    assert_ne!(started["result"]["isError"], Value::Bool(true));
    let run_id = started["result"]["structuredContent"]["run_id"]
        .as_str()
        .expect("structuredContent carries run_id");
    assert_ne!(run_id, "");
    let text_body = started["result"]["content"][0]["text"]
        .as_str()
        .expect("JSON text block");
    let parsed_body: Value = serde_json::from_str(text_body).unwrap();
    assert_eq!(parsed_body["run_id"], run_id);

    // 5. Call run_finish with an unknown run_id -> isError: true + CommandError + fix first
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "run_finish",
                "arguments": { "run_id": "nonexistent-run-id" }
            }
        }),
    );
    let failed = stdout
        .try_next()
        .expect("strict JSON-RPC line on stdout")
        .expect("run_finish error reply");
    assert_eq!(failed["id"], 4);
    assert_eq!(failed["result"]["isError"], Value::Bool(true));
    let err_obj = &failed["result"]["structuredContent"];
    assert_eq!(err_obj["code"], "run_not_found");
    assert_eq!(err_obj["group"], "program");
    assert_eq!(err_obj["retryable"], Value::Bool(false));
    assert_eq!(err_obj["operation"], "run.finish");
    if let Some(fix) = err_obj["fix"].as_str() {
        let text = failed["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with(fix), "fix must come first: {text}");
    }

    // Close stdin cleanly and confirm no stray bytes follow on stdout
    drop(stdin);
    assert_eq!(
        stdout.try_next().expect("clean EOF on stdout"),
        None,
        "no trailing non-JSON-RPC output on stdout"
    );
    let stderr = stdout.stderr_to_end();
    assert!(
        !stderr.is_empty(),
        "trace logs went to stderr, never stdout"
    );
    let status = process.child().wait().unwrap();
    record_command(&env, &["mcp"], status.code()).unwrap();
    assert!(status.success(), "mcp server exited cleanly: {status}");
}

/// Covers: `story:11-222`, `story:11-229`, `command:mcp`
#[test]
fn mcp_stdio_rmcp_client_connects_and_calls_tools_on_binary() {
    let env = TestEnv::new();
    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut command = tokio::process::Command::new(COLLIE);
        command
            .env_clear()
            .envs(env.env_os())
            .args(["mcp", "--attached"]);

        let transport = TokioChildProcess::new(command).expect("spawn goodfetch-collie mcp");
        let client = ().serve(transport).await.expect("rmcp initialized");

        let info = client.peer_info().expect("server info");
        assert_eq!(
            info.server_info.as_ref().map(|s| s.name.as_str()),
            Some("goodfetch-collie")
        );
        assert!(info.instructions.is_some());

        let tools = client.list_all_tools().await.expect("list_all_tools");
        assert!(tools.iter().any(|t| t.name == "run_start"));

        let started = client
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("run_start succeeded");
        assert_ne!(started.is_error, Some(true));
        let run_id = started
            .structured_content
            .as_ref()
            .and_then(|v| v["run_id"].as_str())
            .expect("run_id returned")
            .to_owned();

        let mut finish_args = Map::new();
        finish_args.insert("run_id".to_owned(), Value::String(run_id));
        let finished = client
            .call_tool(CallToolRequestParams::new("run_finish").with_arguments(finish_args))
            .await
            .expect("run_finish succeeded");
        assert_ne!(finished.is_error, Some(true));

        let _ = client.cancel().await;
    });
    record_command(&env, &["mcp"], None).unwrap();
}

/// Covers: `story:11-223`, `story:11-224`, `setting:mcp.profile`
#[test]
fn mcp_stdio_profile_flag_and_setting_select_profile() {
    let env = TestEnv::new();
    let config_dir = env.home().join("0.0");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("configuration.toml"),
        "version = \"0.1\"\n\n[settings.mcp]\nprofile = \"run\"\n",
    )
    .unwrap();

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        // 1. Without --profile, `mcp.profile = "run"` from user configuration applies.
        let mut cmd_setting = tokio::process::Command::new(COLLIE);
        cmd_setting
            .env_clear()
            .envs(env.env_os())
            .args(["mcp", "--attached"]);
        let client_run =
            ().serve(TokioChildProcess::new(cmd_setting).expect("spawn mcp with setting"))
                .await
                .expect("rmcp initialized");
        let run_info = client_run.peer_info().expect("server info");
        assert!(
            run_info
                .instructions
                .as_deref()
                .is_some_and(|s| s.contains("`run`")),
            "instructions should name `run` profile: {:?}",
            run_info.instructions
        );
        let run_tools = client_run.list_all_tools().await.expect("list_all_tools");
        assert!(run_tools.iter().any(|t| t.name == "run_start"));
        assert!(
            !run_tools.iter().any(|t| t.name == "page_goto"),
            "run profile must not expose page tools"
        );
        let _ = client_run.cancel().await;

        // 2. `--profile code` overrides `mcp.profile` and offers no per-operation tools.
        let mut cmd_code = tokio::process::Command::new(COLLIE);
        cmd_code
            .env_clear()
            .envs(env.env_os())
            .args(["mcp", "--attached", "--profile", "code"]);
        let client_code =
            ().serve(TokioChildProcess::new(cmd_code).expect("spawn mcp --profile code"))
                .await
                .expect("rmcp initialized");
        let code_info = client_code.peer_info().expect("server info");
        assert!(
            code_info
                .instructions
                .as_deref()
                .is_some_and(|s| s.contains("`code`")),
            "instructions should name `code` profile: {:?}",
            code_info.instructions
        );
        let code_tools = client_code.list_all_tools().await.expect("list_all_tools");
        assert!(
            code_tools.is_empty(),
            "code profile must offer no per-operation tools"
        );
        let _ = client_code.cancel().await;
    });
}

/// Covers: `story:11-234`
#[test]
fn mcp_stdio_serves_embedded_docs_and_skills_matching_skill_install_digests() {
    use std::collections::BTreeMap;

    use goodfetch_mcp::resources::{LLMS_TXT_URI, SKILL_TREE_DIGEST_META_KEY};
    use rmcp::model::{
        GetSkillRequestParams, ReadResourceRequestParams, ResourceContents, SkillResources,
    };

    let env = TestEnv::new();
    let installed = goodfetch_test_support::cli(&env, COLLIE)
        .args(["skill", "install", "--json"])
        .json("SkillsInstalled")
        .unwrap();
    let installed_digests: BTreeMap<String, String> = installed.documents[0]["installed"]
        .as_array()
        .expect("installed array")
        .iter()
        .map(|entry| {
            (
                entry["name"].as_str().unwrap().to_owned(),
                entry["digest"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_ne!(installed_digests.len(), 0);

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut cmd = tokio::process::Command::new(COLLIE);
        cmd.env_clear()
            .envs(env.env_os())
            .args(["mcp", "--attached", "--profile", "code"]);
        let client =
            ().serve(TokioChildProcess::new(cmd).expect("spawn mcp --profile code"))
                .await
                .expect("rmcp initialized");

        assert_eq!(
            client.list_all_tools().await.expect("list_all_tools").len(),
            0
        );

        let resources = client.list_resources(None).await.expect("list_resources");
        assert!(resources.resources.iter().any(|r| r.uri == LLMS_TXT_URI));
        assert!(
            resources
                .resources
                .iter()
                .any(|r| r.uri == "goodfetch://docs/runs.md")
        );

        let llms = client
            .read_resource(ReadResourceRequestParams::new(LLMS_TXT_URI))
            .await
            .expect("read llms.txt");
        let ResourceContents::TextResourceContents { text, .. } = &llms.contents[0] else {
            panic!("expected text llms.txt");
        };
        assert!(text.contains("goodfetch://docs/runs.md"));

        let listed = client.list_skills(None).await.expect("list_skills");
        let mut served_digests = BTreeMap::new();
        for skill in &listed.skills {
            skill.validate().expect("SEP-2640 skill validation");
            let fetched = client
                .get_skill(GetSkillRequestParams::new(skill.uri.clone()))
                .await
                .expect("get_skill");
            assert_eq!(fetched.skill, *skill);

            let tree_digest = skill
                .meta
                .as_ref()
                .and_then(|m| m.get(SKILL_TREE_DIGEST_META_KEY))
                .and_then(Value::as_str)
                .expect("goodfetch_digest metadata")
                .to_owned();
            served_digests.insert(skill.name().to_owned(), tree_digest);

            let SkillResources::Files(ref files) = skill.resources else {
                panic!("expected static skill files with digests");
            };
            for file in files {
                let read = client
                    .read_resource(ReadResourceRequestParams::new(file.uri.clone()))
                    .await
                    .expect("read skill file");
                let ResourceContents::TextResourceContents { text, .. } = &read.contents[0] else {
                    panic!("expected text skill resource");
                };
                file.verify(text.as_bytes())
                    .expect("skill file digest verification");
            }
        }
        assert_eq!(served_digests, installed_digests);

        let _ = client.cancel().await;
    });
}

/// Covers: `story:11-220`, `command:mcp`
#[test]
fn mcp_http_startup_record_pure_stdout_and_endpoint_table() {
    use std::io::{BufRead as _, BufReader, Read as _};
    use std::net::SocketAddr;

    use goodfetch_test_support::{Endpoint, EndpointRunner, Listener, ListenerKind};
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;

    let env = TestEnv::new();
    // Turn logging up to `trace` via user config so any stray log line on
    // stdout is caught (ADR 0070).
    let config_dir = env.home().join("0.0");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("configuration.toml"),
        "version = \"0.1\"\n\n[settings.log]\nlevel = \"trace\"\n",
    )
    .unwrap();

    // Helper to launch `goodfetch-collie mcp --http --attached` and read its one stdout record,
    // draining stderr on a reader thread so trace logs never block the pipe.
    let spawn_http = |env: &TestEnv| {
        let mut command = std::process::Command::new(COLLIE);
        command
            .env_clear()
            .envs(env.env_os())
            .args(["mcp", "--http", "--attached"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let process = env.spawn(&mut command).unwrap();
        let stdout = process.child().stdout.take().unwrap();
        let stderr = process.child().stderr.take().unwrap();
        let stderr_thread = std::thread::spawn(move || {
            let mut buf = String::new();
            let mut reader = BufReader::new(stderr);
            let _ = reader.read_to_string(&mut buf);
            buf
        });
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let read = reader.read_line(&mut line).unwrap();
        assert!(read > 0, "mcp --http must print startup record on stdout");
        let record: Value = serde_json::from_str(line.trim()).expect("valid JSON startup record");
        let address = record["address"]
            .as_str()
            .expect("address field")
            .to_owned();
        let token = record["token"].as_str().expect("token field").to_owned();
        (process, reader, stderr_thread, address, token)
    };

    // Launch once to get an expired per-launch token from an earlier launch.
    let (earlier, _earlier_stdout, earlier_stderr, _earlier_addr, expired_token) = spawn_http(&env);
    let _ = earlier.child().kill();
    let _ = earlier.child().wait();
    let _ = earlier_stderr.join();

    // Launch the server under test.
    let (process, mut stdout_reader, stderr_thread, url, token) = spawn_http(&env);
    assert_ne!(
        token, expired_token,
        "each launch generates a fresh random token"
    );
    assert_eq!(token.len(), 64);
    assert!(
        url.starts_with("http://127.0.0.1:") && url.ends_with("/mcp"),
        "loopback default expected: {url}"
    );
    let parsed_url = url::Url::parse(&url).unwrap();
    let socket_addr: SocketAddr = format!(
        "{}:{}",
        parsed_url.host_str().unwrap(),
        parsed_url.port().unwrap()
    )
    .parse()
    .unwrap();

    // Run every applicable row of the endpoint table (`mcp_http`) and verify Audit log entries.
    let listener = Listener::new(
        ListenerKind::McpHttp,
        Endpoint::McpHttp {
            address: socket_addr,
        },
        token.clone(),
    )
    .with_other_listener_token("other-listener-token-00000000000000000000000000000000000000000000")
    .with_expired_token(expired_token);

    let ran = EndpointRunner::new(crate::endpoint::audit_verifier(&env, "mcp_http")).run(&listener);
    assert_eq!(ran, Ok(()), "EndpointRunner failed on mcp_http: {ran:?}");

    // Verify a real `rmcp` Streamable HTTP client connects and executes tools.
    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let http = reqwest_client(&[]);
        let transport = StreamableHttpClientTransport::with_client(
            http,
            StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
        );
        let client = ().serve(transport).await.expect("rmcp http initialized");
        let tools = client.list_all_tools().await.expect("list_all_tools");
        assert!(tools.iter().any(|t| t.name == "run_start"));
        let started = client
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("run_start over HTTP");
        assert_ne!(started.is_error, Some(true));
        let run_id = started
            .structured_content
            .as_ref()
            .and_then(|v| v["run_id"].as_str())
            .expect("run_id")
            .to_owned();
        let mut finish_args = Map::new();
        finish_args.insert("run_id".to_owned(), Value::String(run_id));
        let finished = client
            .call_tool(CallToolRequestParams::new("run_finish").with_arguments(finish_args))
            .await
            .expect("run_finish over HTTP");
        assert_ne!(finished.is_error, Some(true));
        let _ = client.cancel().await;
    });

    // Stop server and assert stdout carried NOTHING beyond the single startup record,
    // while trace logs went to stderr.
    let _ = process.child().kill();
    let status = process.child().wait().ok();
    record_command(&env, &["mcp"], status.and_then(|s| s.code())).unwrap();
    let mut trailing = String::new();
    stdout_reader.read_to_string(&mut trailing).unwrap();
    let stderr = stderr_thread.join().unwrap();
    assert!(
        trailing.is_empty(),
        "stdout must carry nothing after the startup record: {trailing:?}"
    );
    assert!(
        !stderr.is_empty(),
        "trace logs must go to stderr, never stdout"
    );
}

/// Covers: `story:11-231`
#[test]
fn mcp_http_two_concurrent_sessions_run_independently_on_binary() {
    use std::io::{BufRead as _, BufReader};

    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;

    let env = TestEnv::new();
    let mut command = std::process::Command::new(COLLIE);
    command
        .env_clear()
        .envs(env.env_os())
        .args(["mcp", "--http", "--attached"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let process = env.spawn(&mut command).unwrap();
    let stdout = process.child().stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let record: Value = serde_json::from_str(line.trim()).unwrap();
    let url = record["address"].as_str().unwrap().to_owned();
    let token = record["token"].as_str().unwrap().to_owned();

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let client_a = ()
            .serve(StreamableHttpClientTransport::with_client(
                reqwest_client(&[]),
                StreamableHttpClientTransportConfig::with_uri(url.clone())
                    .auth_header(token.clone()),
            ))
            .await
            .expect("client A initialized");

        let client_b = ()
            .serve(StreamableHttpClientTransport::with_client(
                reqwest_client(&[]),
                StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
            ))
            .await
            .expect("client B initialized");

        let (res_a, res_b) = tokio::join!(
            client_a.call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new())),
            client_b.call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new())),
        );
        let run_a = res_a
            .expect("session A run_start")
            .structured_content
            .unwrap()["run_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let run_b = res_b
            .expect("session B run_start")
            .structured_content
            .unwrap()["run_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(run_a, run_b);

        // Cancel session A while session B finishes its run unaffected.
        let _ = client_a.cancel().await;
        let mut finish_b = Map::new();
        finish_b.insert("run_id".to_owned(), Value::String(run_b));
        let finished_b = client_b
            .call_tool(CallToolRequestParams::new("run_finish").with_arguments(finish_b))
            .await
            .expect("session B run_finish succeeds after session A closes");
        assert_ne!(finished_b.is_error, Some(true));

        let _ = client_b.cancel().await;
    });

    let _ = process.child().kill();
    let _ = process.child().wait();
}

fn reqwest_client(extra_roots: &[rustls::pki_types::CertificateDer<'static>]) -> reqwest::Client {
    let mut roots = rustls::RootCertStore::empty();
    for cert in extra_roots {
        roots.add(cert.clone()).unwrap();
    }
    let tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        goodfetch_test_support::ring_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .no_proxy()
        .build()
        .unwrap()
}

/// Covers: `story:11-221`, `setting:mcp.oauth.issuer`, `setting:mcp.oauth.audience`, `setting:daemon.tls.cert_file`, `setting:daemon.tls.key_file`, `error:setting_invalid`
#[test]
fn mcp_http_non_loopback_refuses_without_tls_or_oauth_keys() {
    let run_remote = |config_toml: &str| {
        let env = TestEnv::new();
        if !config_toml.is_empty() {
            env.user_configuration(config_toml);
        }
        std::process::Command::new(COLLIE)
            .env_clear()
            .envs(env.env_os())
            .args(["mcp", "--http", "0.0.0.0:0", "--attached"])
            .output()
            .unwrap()
    };

    // 1. No TLS at all -> refused with `setting_invalid` naming `daemon.tls.*`.
    let no_tls = run_remote("");
    assert!(!no_tls.status.success());
    let stderr = String::from_utf8_lossy(&no_tls.stderr);
    assert!(stderr.contains("setting_invalid"), "stderr: {stderr}");
    assert!(stderr.contains("daemon.tls.cert_file"), "stderr: {stderr}");
    assert!(stderr.contains("daemon.tls.key_file"), "stderr: {stderr}");

    // 2. TLS files set, missing `mcp.oauth.issuer` -> refused naming `mcp.oauth.issuer`.
    let env_tls = TestEnv::new();
    let key_pair = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .unwrap()
        .self_signed(&key_pair)
        .unwrap();
    let cert_path = env_tls.folder().join("mcp.crt");
    let key_path = env_tls.folder().join("mcp.key");
    std::fs::write(&cert_path, cert.pem()).unwrap();
    std::fs::write(&key_path, key_pair.serialize_pem()).unwrap();

    let no_issuer = run_remote(&format!(
        "daemon.tls.cert_file = {}\ndaemon.tls.key_file = {}\n",
        toml::Value::String(cert_path.display().to_string()),
        toml::Value::String(key_path.display().to_string()),
    ));
    assert!(!no_issuer.status.success());
    let stderr = String::from_utf8_lossy(&no_issuer.stderr);
    assert!(stderr.contains("setting_invalid"), "stderr: {stderr}");
    assert!(stderr.contains("mcp.oauth.issuer"), "stderr: {stderr}");

    // 3. TLS + `mcp.oauth.issuer` set, missing `mcp.oauth.audience` -> refused naming `mcp.oauth.audience`.
    let no_audience = run_remote(&format!(
        "daemon.tls.cert_file = {}\n\
         daemon.tls.key_file = {}\n\
         mcp.oauth.issuer = \"https://auth.example.test\"\n",
        toml::Value::String(cert_path.display().to_string()),
        toml::Value::String(key_path.display().to_string()),
    ));
    assert!(!no_audience.status.success());
    let stderr = String::from_utf8_lossy(&no_audience.stderr);
    assert!(stderr.contains("setting_invalid"), "stderr: {stderr}");
    assert!(stderr.contains("mcp.oauth.audience"), "stderr: {stderr}");

    // 4. `daemon.tls.upstream = true` without OAuth keys -> refused naming `mcp.oauth.issuer`.
    let upstream_no_oauth = run_remote("daemon.tls.upstream = true\n");
    assert!(!upstream_no_oauth.status.success());
    let stderr = String::from_utf8_lossy(&upstream_no_oauth.stderr);
    assert!(stderr.contains("setting_invalid"), "stderr: {stderr}");
    assert!(stderr.contains("mcp.oauth.issuer"), "stderr: {stderr}");
}

/// Starts a minimal local OAuth 2.1 authorization server stub serving RFC 8414
/// metadata and an Ed25519 JWKS on loopback TCP, returning `(issuer, signing_key, kid, shutdown_tx)`.
#[expect(
    clippy::disallowed_types,
    reason = "integration test spawns a local loopback OAuth authorization server stub"
)]
fn start_local_oauth_stub(
    rt: &tokio::runtime::Runtime,
) -> (
    String,
    ed25519_dalek::SigningKey,
    String,
    tokio::sync::oneshot::Sender<()>,
) {
    use data_encoding::BASE64URL_NOPAD;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let signing_key = ed25519_dalek::SigningKey::from_bytes(&[0x5Au8; 32]);
    let x = BASE64URL_NOPAD.encode(signing_key.verifying_key().as_bytes());
    let kid = "collie-it-ed25519".to_owned();
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let kid_clone = kid.clone();

    rt.spawn(async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let issuer = format!("http://{addr}");
        let metadata = serde_json::to_string(&json!({
            "issuer": issuer,
            "jwks_uri": format!("{issuer}/jwks.json"),
        }))
        .unwrap();
        let jwks = serde_json::to_string(&json!({
            "keys": [{
                "kty": "OKP",
                "crv": "Ed25519",
                "kid": kid_clone,
                "use": "sig",
                "alg": "EdDSA",
                "x": x,
            }]
        }))
        .unwrap();
        let _ = addr_tx.send(issuer);

        loop {
            let accepted = tokio::select! {
                _ = &mut stop_rx => break,
                res = listener.accept() => res,
            };
            let Ok((mut stream, _)) = accepted else {
                break;
            };
            let mut buf = [0u8; 4096];
            let Ok(n) = stream.read(&mut buf).await else {
                continue;
            };
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let (status, body) = match path {
                "/.well-known/oauth-authorization-server" => ("200 OK", metadata.as_str()),
                "/jwks.json" => ("200 OK", jwks.as_str()),
                _ => ("404 Not Found", "{}"),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    let issuer = addr_rx.recv().expect("stub issuer address");
    (issuer, signing_key, kid, stop_tx)
}

fn sign_test_jwt(key: &ed25519_dalek::SigningKey, kid: &str, claims: &Value) -> String {
    use data_encoding::BASE64URL_NOPAD;
    use ed25519_dalek::Signer as _;
    let header = json!({ "alg": "EdDSA", "typ": "JWT", "kid": kid });
    let input = format!(
        "{}.{}",
        BASE64URL_NOPAD.encode(header.to_string().as_bytes()),
        BASE64URL_NOPAD.encode(claims.to_string().as_bytes()),
    );
    let sig = key.sign(input.as_bytes());
    format!("{input}.{}", BASE64URL_NOPAD.encode(&sig.to_bytes()))
}

/// Covers: `story:11-221`, `setting:mcp.oauth.issuer`, `setting:mcp.oauth.audience`, `setting:daemon.tls.cert_file`, `setting:daemon.tls.key_file`
#[test]
fn mcp_http_remote_tls_oauth_validates_tokens_and_never_passes_through_to_scripted_engine() {
    use std::io::{BufRead as _, BufReader, Read as _};

    use goodfetch_test_support::{SCRIPTED_DAEMON_TOKEN, Tool};
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;

    let env = TestEnv::new();
    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    // 1. Start the Scripted engine as the major's Daemon (`--mode socket`),
    // recording every `hello` and RPC call to `record.jsonl`.
    let script_path = env.folder().join("mcp-oauth-script.json");
    let record_path = env.folder().join("mcp-oauth-record.jsonl");
    let script = json!({
        "description": "Accepts MCP Daemon hello with the Daemon token and one run.start call",
        "steps": [
            {
                "expect": {
                    "method": "hello",
                    "params": {
                        "protocol_version": "0.1",
                        "surface": "mcp",
                        "form": "tool",
                        "needs": "collie",
                        "product_version": env!("CARGO_PKG_VERSION"),
                        "token": SCRIPTED_DAEMON_TOKEN,
                        "log_level": "warn"
                    }
                }
            },
            {
                "reply": {
                    "result": {
                        "protocol_version": "0.1",
                        "product": "collie",
                        "product_version": env!("CARGO_PKG_VERSION"),
                        "engine_instance": "0123456789abcdef",
                        "max_calls_in_flight": 16,
                        "timeouts": []
                    }
                }
            },
            {
                "expect": {
                    "method": "events.subscribe",
                    "params": {}
                }
            },
            {
                "expect": {
                    "method": "$/credit",
                    "params": {
                        "id": 2,
                        "credits": 16
                    }
                }
            },
            {
                "expect": {
                    "method": "run.start",
                    "params": {}
                }
            },
            {
                "reply": {
                    "result": {
                        "run_id": "run-from-scripted-engine"
                    }
                }
            }
        ]
    });
    std::fs::write(&script_path, serde_json::to_vec_pretty(&script).unwrap()).unwrap();

    let scripted_bin = goodfetch_test_support::tools()
        .unwrap()
        .path(Tool::ScriptedEngine)
        .unwrap()
        .to_path_buf();
    let mut scripted_cmd = std::process::Command::new(scripted_bin);
    scripted_cmd
        .env_clear()
        .envs(env.env_os())
        .args([
            "--script",
            script_path.to_str().unwrap(),
            "--mode",
            "socket",
            "--record",
            record_path.to_str().unwrap(),
            "--token",
            SCRIPTED_DAEMON_TOKEN,
            "--product-version",
            env!("CARGO_PKG_VERSION"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let scripted_proc = env.spawn(&mut scripted_cmd).unwrap();
    let mut scripted_stdout = BufReader::new(scripted_proc.child().stdout.take().unwrap());
    let scripted_stderr = scripted_proc.child().stderr.take().unwrap();
    let scripted_stderr_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        let mut reader = BufReader::new(scripted_stderr);
        let _ = reader.read_to_string(&mut buf);
        buf
    });
    let mut ready_line = String::new();
    assert!(
        scripted_stdout.read_line(&mut ready_line).unwrap() > 0,
        "scripted engine must announce readiness"
    );

    // 2. Start local OAuth 2.1 authorization server stub + self-signed TLS cert.
    let (issuer, signing_key, kid, stop_stub) = start_local_oauth_stub(&rt);
    let audience = "https://mcp.remote.test/mcp";

    let key_pair = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
        .unwrap()
        .self_signed(&key_pair)
        .unwrap();
    let cert_path = env.folder().join("mcp-remote.crt");
    let key_path = env.folder().join("mcp-remote.key");
    std::fs::write(&cert_path, cert.pem()).unwrap();
    std::fs::write(&key_path, key_pair.serialize_pem()).unwrap();

    env.user_configuration(&format!(
        "daemon.tls.cert_file = {}\n\
         daemon.tls.key_file = {}\n\
         mcp.oauth.issuer = \"{issuer}\"\n\
         mcp.oauth.audience = \"{audience}\"\n",
        toml::Value::String(cert_path.display().to_string()),
        toml::Value::String(key_path.display().to_string()),
    ));

    // 3. Start `goodfetch-collie mcp --http 0.0.0.0:0 --daemon` (non-loopback + TLS + OAuth 2.1).
    let mut mcp_cmd = std::process::Command::new(COLLIE);
    mcp_cmd
        .env_clear()
        .envs(env.env_os())
        .args(["mcp", "--http", "0.0.0.0:0", "--daemon"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mcp_proc = env.spawn(&mut mcp_cmd).unwrap();
    let mut mcp_stdout = BufReader::new(mcp_proc.child().stdout.take().unwrap());
    let mcp_stderr = mcp_proc.child().stderr.take().unwrap();
    let mcp_stderr_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        let mut reader = BufReader::new(mcp_stderr);
        let _ = reader.read_to_string(&mut buf);
        buf
    });
    let mut startup_line = String::new();
    assert!(
        mcp_stdout.read_line(&mut startup_line).unwrap() > 0,
        "remote mcp --http must print startup record"
    );
    let startup: Value = serde_json::from_str(startup_line.trim()).unwrap();
    let bound_url = startup["address"].as_str().unwrap();
    assert!(
        bound_url.starts_with("https://") && bound_url.ends_with("/mcp"),
        "expected https startup address: {bound_url}"
    );
    assert!(
        startup.get("token").is_none(),
        "remote OAuth MCP server must not emit a shared-secret launch token: {startup}"
    );
    let port = url::Url::parse(bound_url).unwrap().port().unwrap();

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let valid_token = sign_test_jwt(
        &signing_key,
        &kid,
        &json!({
            "iss": issuer,
            "aud": audience,
            "exp": now_secs + 600,
            "sub": "remote-mcp-user"
        }),
    );

    // 4. Exercise RFC 9728 metadata, token rejections, and a real `rmcp` HTTPS call.
    rt.block_on(async {
        let https = reqwest_client(&[cert.der().clone()]);
        let base = format!("https://localhost:{port}");
        let mcp_url = format!("{base}/mcp");

        // RFC 9728 metadata names the configured issuer and audience.
        let meta_resp = https
            .get(format!("{base}/.well-known/oauth-protected-resource"))
            .send()
            .await
            .unwrap();
        assert_eq!(meta_resp.status(), 200);
        let meta: Value = meta_resp.json().await.unwrap();
        assert_eq!(meta["resource"], audience);
        assert_eq!(meta["authorization_servers"], json!([issuer]));
        assert_eq!(meta["bearer_methods_supported"], json!(["header"]));

        let init_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "remote-oauth-binary-test", "version": "1.0.0" }
            }
        });

        // Missing token -> 401 with resource_metadata.
        let missing = https
            .post(&mcp_url)
            .header("Accept", "application/json, text/event-stream")
            .json(&init_body)
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), 401);
        assert!(
            missing
                .headers()
                .get("www-authenticate")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("resource_metadata=")
        );

        // Wrong issuer, wrong audience, and expired tokens -> 401.
        for bad_claims in [
            json!({ "iss": "https://wrong-issuer.invalid", "aud": audience, "exp": now_secs + 600 }),
            json!({ "iss": issuer, "aud": "https://wrong-audience.invalid/mcp", "exp": now_secs + 600 }),
            json!({ "iss": issuer, "aud": audience, "exp": now_secs - 60 }),
        ] {
            let bad = sign_test_jwt(&signing_key, &kid, &bad_claims);
            let resp = https
                .post(&mcp_url)
                .header("Authorization", format!("Bearer {bad}"))
                .header("Accept", "application/json, text/event-stream")
                .json(&init_body)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 401, "must refuse claims {bad_claims}");
        }

        // Valid OAuth token -> real `rmcp` Streamable HTTP client calls `run_start`.
        let client = ()
            .serve(StreamableHttpClientTransport::with_client(
                https,
                StreamableHttpClientTransportConfig::with_uri(mcp_url)
                    .auth_header(valid_token.clone()),
            ))
            .await
            .expect("rmcp HTTPS client initialized");
        let started = client
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("run_start via remote OAuth MCP server");
        assert_ne!(started.is_error, Some(true));
        assert_eq!(
            started.structured_content.as_ref().unwrap()["run_id"],
            "run-from-scripted-engine"
        );
        let _ = client.cancel().await;
    });

    // 5. Stop MCP server gracefully so `BoundHttpServer::serve` closes its
    // stateless `EngineLink` with TCP FIN (avoiding `TerminateProcess` -> TCP
    // RST -> `WSAECONNRESET` in the Scripted engine on Windows), and verify
    // the Scripted engine exited cleanly and NEVER received any part of the
    // OAuth bearer token in `hello` or tool calls.
    #[cfg(unix)]
    mcp_proc
        .terminate()
        .expect("signal remote MCP server with SIGTERM");
    #[cfg(windows)]
    mcp_proc
        .interrupt()
        .expect("signal remote MCP server with CTRL_BREAK_EVENT");
    let Some(mcp_status) = mcp_proc
        .wait_within(Duration::from_secs(15))
        .expect("wait for graceful remote MCP server shutdown")
    else {
        let _ = mcp_proc.stop();
        let mcp_stderr = mcp_stderr_thread.join().unwrap_or_default();
        let scripted_stderr = scripted_stderr_thread.join().unwrap_or_default();
        panic!(
            "remote MCP server did not exit gracefully within 15s\n--- mcp stderr ---\n{mcp_stderr}\n--- scripted stderr ---\n{scripted_stderr}"
        );
    };
    let mcp_stderr = mcp_stderr_thread.join().unwrap_or_default();
    let Some(scripted_status) = scripted_proc
        .wait_within(Duration::from_secs(15))
        .expect("wait for scripted engine exit")
    else {
        let _ = scripted_proc.stop();
        let scripted_stderr = scripted_stderr_thread.join().unwrap_or_default();
        panic!(
            "scripted engine did not exit within 15s after graceful MCP stop (mcp_status={mcp_status})\n--- mcp stderr ---\n{mcp_stderr}\n--- scripted stderr ---\n{scripted_stderr}"
        );
    };
    let scripted_stderr = scripted_stderr_thread.join().unwrap_or_default();
    assert!(
        mcp_status.success(),
        "remote MCP server must exit cleanly on graceful shutdown: {mcp_status}\n--- mcp stderr ---\n{mcp_stderr}\n--- scripted stderr ---\n{scripted_stderr}"
    );
    assert!(
        scripted_status.success(),
        "scripted engine must play hello + run.start cleanly: {scripted_status}\n--- mcp stderr ---\n{mcp_stderr}\n--- scripted stderr ---\n{scripted_stderr}"
    );
    let _ = stop_stub.send(());

    let recorded = std::fs::read_to_string(&record_path).unwrap();
    assert!(
        recorded.contains("\"hello\""),
        "record must include hello: {recorded}"
    );
    assert!(
        recorded.contains("\"run.start\""),
        "record must include run.start: {recorded}"
    );
    assert!(
        recorded.contains(SCRIPTED_DAEMON_TOKEN),
        "hello must authenticate to Daemon with the Daemon's own token"
    );
    for segment in std::iter::once(valid_token.as_str()).chain(valid_token.split('.')) {
        assert!(
            !recorded.contains(segment),
            "OAuth bearer token segment leaked to Scripted engine: {recorded}"
        );
    }
}

/// Covers: `story:11-234`
#[test]
fn mcp_embeds_every_collie_docs_page_including_index_and_mcp_frameworks() {
    let env = TestEnv::new();

    let mut cmd = std::process::Command::new(COLLIE);
    cmd.env_clear()
        .envs(env.env_os())
        .args(["mcp", "--attached", "--profile", "code"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = env.spawn(&mut cmd).unwrap();
    let mut stdin = child.child().stdin.take().unwrap();
    let mut stdout = BufReader::new(child.child().stdout.take().unwrap());

    let send = |stdin: &mut std::process::ChildStdin,
                stdout: &mut BufReader<std::process::ChildStdout>,
                req: Value|
     -> Value {
        let mut line = serde_json::to_vec(&req).unwrap();
        line.push(b'\n');
        stdin.write_all(&line).unwrap();
        stdin.flush().unwrap();
        let mut resp = String::new();
        assert!(stdout.read_line(&mut resp).unwrap() > 0);
        serde_json::from_str(resp.trim()).unwrap()
    };

    let init = send(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "docs-coverage-test", "version": "1.0.0" }
            }
        }),
    );
    assert!(init.get("result").is_some());
    let notif = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    stdin
        .write_all(format!("{}\n", serde_json::to_string(&notif).unwrap()).as_bytes())
        .unwrap();
    stdin.flush().unwrap();

    let list = send(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "resources/list",
            "params": {}
        }),
    );
    let uris: std::collections::BTreeSet<String> = list["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap().to_owned())
        .collect();

    assert!(
        uris.contains("goodfetch://docs/index.md"),
        "index.md must be served: {uris:?}"
    );
    assert!(
        uris.contains("goodfetch://docs/mcp-frameworks.md"),
        "mcp-frameworks.md must be served: {uris:?}"
    );
    assert!(
        !uris.contains("goodfetch://docs/throughput.md"),
        "Foxhound-only throughput.md must not be served by Collie: {uris:?}"
    );

    // Every Collie-applicable docs/*.md file on disk must be embedded.
    let docs_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("docs");
    for entry in std::fs::read_dir(&docs_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        let is_foxhound_only = raw
            .lines()
            .take(10)
            .any(|line| line.trim() == "products: [foxhound]");
        let name = path.file_name().unwrap().to_str().unwrap();
        let expected_uri = format!("goodfetch://docs/{name}");
        if is_foxhound_only {
            assert!(
                !uris.contains(&expected_uri),
                "{expected_uri} is Foxhound-only"
            );
        } else {
            assert!(
                uris.contains(&expected_uri),
                "missing Collie doc page {expected_uri} in MCP resources: {uris:?}"
            );
        }
    }

    // Verify index.md renders only Collie blocks, not Foxhound-only blocks.
    let index_read = send(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "resources/read",
            "params": { "uri": "goodfetch://docs/index.md" }
        }),
    );
    let index_text = index_read["result"]["contents"][0]["text"]
        .as_str()
        .unwrap();
    assert!(index_text.contains("Goodfetch Collie drives a browser"));
    assert!(!index_text.contains("Goodfetch Foxhound crawls sites"));

    drop(stdin);
    let _ = child.child().wait();
}

/// Regression test for S4: `mcp --http <occupied-addr>` fails to bind and
/// exits promptly without hanging on `wait_for_shutdown_signal()` / `audit_owner.stop()`.
///
/// Covers: `story:11-220`
#[test]
fn mcp_http_bind_error_exits_promptly_without_hanging() {
    let env = TestEnv::new();
    #[expect(
        clippy::disallowed_types,
        reason = "test holds a loopback TCP socket to trigger an immediate bind failure in mcp --http"
    )]
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = occupied.local_addr().unwrap();

    let mut cmd = std::process::Command::new(COLLIE);
    cmd.env_clear()
        .envs(env.env_os())
        .args(["mcp", "--attached", "--http", &addr.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = env.spawn(&mut cmd).unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.child().try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "mcp --http hung on early bind error instead of exiting cleanly"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        !status.success(),
        "mcp --http on an already-occupied port must exit non-zero"
    );
    drop(occupied);
}

/// `mcp --http` running an in-process engine must finish `group::resume()`
/// (renewing its *group redirect* row in `usage-ledger.sqlite`) before emitting
/// its `{ address, token }` startup record on stdout.
///
/// Covers: `story:11-220`, `command:mcp`
#[test]
fn mcp_http_in_process_announces_readiness_only_after_group_resume_completes() {
    use std::io::Read as _;
    use std::sync::mpsc;

    let env = TestEnv::new();
    let (ledger, blocker) = crate::daemon_run::form_group_and_lock_redirect_ledger(&env);

    let mut command = std::process::Command::new(COLLIE);
    command
        .env_clear()
        .envs(env.env_os())
        .args(["mcp", "--http", "127.0.0.1:0", "--attached"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let process = env.spawn(&mut command).unwrap();
    let stdout = process.child().stdout.take().unwrap();
    let stderr = process.child().stderr.take().unwrap();
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut buf);
        buf
    });
    let (tx, rx) = mpsc::channel();
    let stdout_thread = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { return };
            if tx.send(line).is_err() {
                return;
            }
        }
    });

    // While `group::resume()` is blocked on the ledger lock, `mcp --http` must
    // not emit its startup record on stdout.
    let premature = rx.recv_timeout(Duration::from_millis(500));
    let _ = blocker.execute_batch("ROLLBACK;");
    drop(blocker);
    assert!(
        matches!(premature, Err(mpsc::RecvTimeoutError::Timeout)),
        "mcp --http announced readiness before group::resume() completed: {premature:?}"
    );

    // Once unblocked, `mcp --http` emits `{ address, token }`, and by that
    // moment the renewed group redirect row must already be in the ledger.
    let record_line = rx
        .recv_timeout(Duration::from_secs(15))
        .expect("mcp --http must emit startup record after group::resume() unblocks");
    let record: Value = serde_json::from_str(record_line.trim()).expect("valid startup JSON");
    let address = record["address"].as_str().expect("address field");
    assert!(
        address.starts_with("http://127.0.0.1:") && address.ends_with("/mcp"),
        "unexpected startup address: {address}"
    );
    assert!(record["token"].is_string(), "{record}");

    let observed = ledger.external_group_redirect().unwrap();
    assert_eq!(
        observed.as_ref().map(|row| row.member_name.as_str()),
        Some("lead"),
        "group::resume() must write the renewed group redirect row before mcp --http announces readiness"
    );

    let _ = process.child().kill();
    let status = process.child().wait().ok();
    record_command(&env, &["mcp"], status.and_then(|s| s.code())).unwrap();
    let _ = stdout_thread.join();
    let _ = stderr_thread.join();
}

/// Real `goodfetch-scripted-engine` binary cancel & progress test (#1359, P14):
/// proves `notifications/cancelled` sends `$/cancel` to the Scripted engine and
/// a `progressToken` receives `run.progress` and `warning` notifications.
///
/// Covers: `story:11-222`, `story:11-229`
#[test]
fn mcp_stdio_forwards_progress_warnings_and_cancel_against_scripted_engine_binary() {
    struct ChildThreadGuard {
        scripted_proc: goodfetch_test_support::Process,
        mcp_proc: goodfetch_test_support::Process,
        scripted_stderr: Option<std::thread::JoinHandle<String>>,
        mcp_stderr: Option<std::thread::JoinHandle<String>>,
        line_thread: Option<std::thread::JoinHandle<()>>,
    }

    impl ChildThreadGuard {
        fn stop_running(&mut self) {
            for proc in [&self.mcp_proc, &self.scripted_proc] {
                let mut child = proc.child();
                if child.try_wait().ok().flatten().is_none() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        fn take_stderr(&mut self) -> (String, String) {
            let s_err = self
                .scripted_stderr
                .take()
                .map(|handle| handle.join().unwrap_or_default())
                .unwrap_or_default();
            let m_err = self
                .mcp_stderr
                .take()
                .map(|handle| handle.join().unwrap_or_default())
                .unwrap_or_default();
            (s_err, m_err)
        }

        fn join_line_thread(&mut self) {
            if let Some(handle) = self.line_thread.take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for ChildThreadGuard {
        fn drop(&mut self) {
            self.stop_running();
            let _ = self.take_stderr();
            self.join_line_thread();
        }
    }

    let env = TestEnv::new();
    let script_path = env.folder().join("mcp-cancel-progress.json");
    let record_path = env.folder().join("mcp-cancel-progress.record.jsonl");
    let token = "scripted-cancel-progress-token";

    let script = json!({
        "description": "Emits progress and warning events for an in-flight call, then receives $/cancel and returns call_cancelled",
        "steps": [
            {
                "expect": {
                    "method": "hello",
                    "params": {
                        "protocol_version": "0.1",
                        "surface": "mcp",
                        "form": "tool",
                        "needs": "collie",
                        "product_version": env!("CARGO_PKG_VERSION"),
                        "token": token,
                        "log_level": "warn"
                    }
                }
            },
            {
                "reply": {
                    "result": {
                        "protocol_version": "0.1",
                        "product": "collie",
                        "product_version": env!("CARGO_PKG_VERSION"),
                        "engine_instance": "01scriptedcancelprogress000",
                        // Two in-flight slots: one for `events.subscribe` (id 2) and one for
                        // tool calls, so a follow-up tool call queues until the engine answers
                        // the cancelled `run.finish` (id 3) and the MCP actor reads that reply.
                        "max_calls_in_flight": 2,
                        "timeouts": []
                    }
                }
            },
            {
                "expect": {
                    "method": "events.subscribe",
                    "params": {
                        "run_id": "run-cancel-progress"
                    }
                }
            },
            {
                "expect": {
                    "method": "$/credit",
                    "params": {
                        "id": 2,
                        "credits": 16
                    }
                }
            },
            {
                "expect": {
                    "method": "run.finish",
                    "params": {
                        "run_id": "run-cancel-progress"
                    }
                }
            },
            {
                "send": {
                    "notification": {
                        "method": "$/events",
                        "params": {
                            "id": 2,
                            "events": [
                                {
                                    "position": 1,
                                    "event": "run.progress",
                                    "data": {
                                        "run_id": "run-cancel-progress",
                                        "position": 1,
                                        "at": "2026-11-28T00:00:00Z",
                                        "lifecycle": "running",
                                        "writer": "live",
                                        "epoch": 1,
                                        "pauses": [],
                                        "message": "halfway there",
                                        "last": false
                                    }
                                }
                            ]
                        }
                    }
                }
            },
            {
                "expect": {
                    "method": "$/credit",
                    "params": {
                        "id": 2,
                        "credits": 1
                    }
                }
            },
            {
                "send": {
                    "notification": {
                        "method": "warning",
                        "params": {
                            "run_id": "run-cancel-progress",
                            "message": "slow upstream site"
                        }
                    }
                }
            },
            {
                "expect": {
                    "method": "$/cancel",
                    "params": {
                        "id": 3
                    }
                }
            },
            {
                "reply": {
                    "error": {
                        "code": -32002,
                        "message": "call cancelled by client",
                        "data": {
                            "code": "call_cancelled",
                            "retryable": false,
                            "fix": "Retry the operation if you still need its result."
                        }
                    }
                }
            },
            {
                "expect": {
                    "method": "$/cancel",
                    "params": {
                        "id": 2
                    }
                }
            },
            {
                "expect": {
                    "method": "run.progress",
                    "params": {
                        "run_id": "run-cancel-progress"
                    }
                }
            },
            {
                "reply": {
                    "result": {
                        "run_id": "run-cancel-progress",
                        "lifecycle": "cancelled"
                    }
                }
            }
        ]
    });
    std::fs::write(&script_path, serde_json::to_vec_pretty(&script).unwrap()).unwrap();

    let scripted_bin = goodfetch_test_support::tools()
        .unwrap()
        .path(Tool::ScriptedEngine)
        .unwrap()
        .to_path_buf();
    let mut scripted_cmd = std::process::Command::new(scripted_bin);
    scripted_cmd
        .env_clear()
        .envs(env.env_os())
        .args([
            "--script",
            script_path.to_str().unwrap(),
            "--mode",
            "socket",
            "--record",
            record_path.to_str().unwrap(),
            "--token",
            token,
            "--product-version",
            env!("CARGO_PKG_VERSION"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let scripted_proc = env.spawn(&mut scripted_cmd).unwrap();
    let mut scripted_stdout = BufReader::new(scripted_proc.child().stdout.take().unwrap());
    let mut ready_line = String::new();
    assert!(
        scripted_stdout.read_line(&mut ready_line).unwrap() > 0,
        "scripted engine must announce readiness"
    );

    let mut mcp_cmd = std::process::Command::new(COLLIE);
    mcp_cmd
        .env_clear()
        .envs(env.env_os())
        .args(["mcp", "--daemon"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mcp_proc = env.spawn(&mut mcp_cmd).unwrap();
    let mcp_stdout_pipe = mcp_proc.child().stdout.take().unwrap();
    let mcp_stderr_pipe = mcp_proc.child().stderr.take().unwrap();
    let scripted_stderr_pipe = scripted_proc.child().stderr.take().unwrap();

    // Drain both child stderr pipes from spawn so verbose logs cannot fill the
    // OS pipe buffer and deadlock either process while the test drives stdio.
    let mcp_stderr_drain = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut pipe = mcp_stderr_pipe;
        let mut output = String::new();
        let _ = pipe.read_to_string(&mut output);
        output
    });
    let scripted_stderr_drain = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut pipe = scripted_stderr_pipe;
        let mut output = String::new();
        let _ = pipe.read_to_string(&mut output);
        output
    });

    let (line_tx, line_rx) = std::sync::mpsc::channel::<Result<String, String>>();
    let line_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(mcp_stdout_pipe);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    let _ = line_tx.send(Err("EOF".to_owned()));
                    break;
                }
                Ok(_) => {
                    if line_tx.send(Ok(line)).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    let _ = line_tx.send(Err(err.to_string()));
                    break;
                }
            }
        }
    });

    // Declared before `stdin` so `stdin` drops first on unwinding, then this
    // guard stops any still-running children (letting pipes hit EOF) and joins
    // all remaining reader threads cleanly on both normal exit and panic.
    let mut cleanup = ChildThreadGuard {
        scripted_proc: scripted_proc.clone(),
        mcp_proc: mcp_proc.clone(),
        scripted_stderr: Some(scripted_stderr_drain),
        mcp_stderr: Some(mcp_stderr_drain),
        line_thread: Some(line_thread),
    };
    let mut stdin = mcp_proc.child().stdin.take().unwrap();

    let write_msg = |stdin: &mut std::process::ChildStdin, value: &Value| {
        let mut bytes = serde_json::to_vec(value).unwrap();
        bytes.push(b'\n');
        stdin.write_all(&bytes).unwrap();
        stdin.flush().unwrap();
    };
    let read_msg = |rx: &std::sync::mpsc::Receiver<Result<String, String>>,
                    cleanup: &mut ChildThreadGuard|
     -> Value {
        match rx.recv_timeout(MESSAGE_DEADLINE) {
            Ok(Ok(line)) => serde_json::from_str(line.trim()).unwrap(),
            other => {
                cleanup.stop_running();
                let (s_err, m_err) = cleanup.take_stderr();
                let rec = std::fs::read_to_string(&record_path).unwrap_or_default();
                panic!(
                    "MCP stdout read failed ({other:?})\nscripted stderr:\n{s_err}\nmcp stderr:\n{m_err}\nrecord:\n{rec}"
                );
            }
        }
    };

    write_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "scripted-cancel-test", "version": "1.0.0" }
            }
        }),
    );
    let init = read_msg(&line_rx, &mut cleanup);
    assert!(init.get("result").is_some());
    write_msg(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );

    write_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "run_finish",
                "arguments": { "run_id": "run-cancel-progress" },
                "_meta": { "progressToken": "prog-1" }
            }
        }),
    );

    // Wait for both progress notifications (run.progress + warning).
    let mut saw_progress = false;
    let mut saw_warning = false;
    for _ in 0..8 {
        let msg = read_msg(&line_rx, &mut cleanup);
        if msg.get("method").and_then(Value::as_str) == Some("notifications/progress") {
            let text = msg["params"]["message"].as_str().unwrap_or_default();
            if text.contains("halfway there") {
                saw_progress = true;
            }
            if text.contains("slow upstream site") {
                saw_warning = true;
            }
            if saw_progress && saw_warning {
                break;
            }
        }
    }
    assert!(
        saw_progress,
        "MCP client must receive run.progress notification"
    );
    assert!(saw_warning, "MCP client must receive warning notification");

    // Cancel the in-flight MCP tool call -> must forward `$/cancel` to Scripted engine.
    write_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": 2, "reason": "user cancelled" }
        }),
    );

    // Synchronize deterministically before closing MCP stdin: because `hello`
    // advertised `max_calls_in_flight: 2` (1 for `events.subscribe`, 1 for
    // `run.finish`), the MCP engine actor retains the cancelled call's slot
    // until it sends `$/cancel`, the Scripted engine writes the `-32002`
    // reply, and the actor reads that reply off the socket. Only then can this
    // follow-up `run_progress` call dispatch and return, guaranteeing the
    // socket has no unread reply bytes (no EPIPE/ECONNRESET race) on teardown.
    write_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "run_progress",
                "arguments": { "run_id": "run-cancel-progress" }
            }
        }),
    );
    let mut after_cancel = None;
    for _ in 0..8 {
        let msg = read_msg(&line_rx, &mut cleanup);
        if msg.get("id") == Some(&json!(3)) {
            after_cancel = Some(msg);
            break;
        }
    }
    let after_cancel = after_cancel.expect("MCP server must answer follow-up call after cancel");
    assert!(
        after_cancel.get("result").is_some(),
        "follow-up call after cancel must succeed: {after_cancel}"
    );
    assert_ne!(
        after_cancel["result"].get("isError"),
        Some(&Value::Bool(true)),
        "follow-up call after cancel must not be an MCP tool error: {after_cancel}"
    );

    // Close MCP stdin cleanly once all scripted steps have been read by MCP.
    drop(stdin);
    let mcp_status = mcp_proc.child().wait().unwrap();
    let scripted_status = scripted_proc.child().wait().unwrap();
    let (s_err, m_err) = cleanup.take_stderr();
    cleanup.join_line_thread();
    if !mcp_status.success() || !scripted_status.success() {
        let rec = std::fs::read_to_string(&record_path).unwrap_or_default();
        panic!(
            "MCP ({mcp_status}) and scripted engine ({scripted_status}) must exit 0 after $/cancel\nscripted stderr:\n{s_err}\nmcp stderr:\n{m_err}\nrecord:\n{rec}"
        );
    }
    let recorded = std::fs::read_to_string(&record_path).unwrap();
    assert!(
        recorded.contains("\"$/cancel\""),
        "Scripted engine record must contain $/cancel: {recorded}"
    );
}

/// An agent using the MCP server reads the same formats (`markdown`, `text`,
/// `links`, `tables`, `metadata`, `html`) from one `page_formats` tool on the
/// page it holds, without a second tool (ADR 0011).
///
/// Covers: `story:6-13`
#[test]
fn mcp_page_formats_reads_markdown_and_other_formats_on_held_page() {
    use std::collections::BTreeSet;

    use goodfetch_protocol::page::{MainContent, PageFormats};
    use goodfetch_test_support::{ProvingGround, browser_cache_in_home};

    const SEED: u64 = 613;

    let env = TestEnv::new();
    env.fail_on_processes_from_home();
    browser_cache_in_home(&env).unwrap();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&proving_ground.description().reaching());

    let article_url = proving_ground.url("extraction.test", "/markdown/mixed/article");
    let nav_only_url = proving_ground.url("extraction.test", "/markdown/none/navigation-only");

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let mut command = tokio::process::Command::new(COLLIE);
        command
            .current_dir(env.folder())
            .env_clear()
            .envs(env.env_os())
            .args(["mcp", "--attached"])
            .kill_on_drop(true);

        let transport = TokioChildProcess::new(command).expect("spawn goodfetch-collie mcp");
        let client = ().serve(transport).await.expect("rmcp initialized");

        // 1. Default `browser` profile exposes `page_formats` as a single read-only tool.
        let tools = client.list_all_tools().await.expect("list_all_tools");
        let formats_tool = tools
            .iter()
            .find(|tool| tool.name == "page_formats")
            .expect("browser profile must expose `page_formats`");
        let annotations = formats_tool
            .annotations
            .as_ref()
            .expect("page_formats must carry tool annotations");
        assert_eq!(annotations.read_only_hint, Some(true));
        assert_eq!(annotations.open_world_hint, Some(false));
        let props = formats_tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .expect("page_formats input schema must declare properties");
        assert!(props.contains_key("page_id"), "{props:?}");
        assert!(props.contains_key("formats"), "{props:?}");
        assert!(props.contains_key("resolve"), "{props:?}");
        assert!(props.contains_key("selection"), "{props:?}");
        let formats_props = props
            .get("formats")
            .and_then(|schema| schema.get("properties"))
            .or_else(|| {
                formats_tool
                    .input_schema
                    .get("$defs")
                    .and_then(|defs| defs.get("FormatsRequest"))
                    .and_then(|schema| schema.get("properties"))
            })
            .and_then(Value::as_object)
            .expect("page_formats schema must declare FormatsRequest properties");
        let schema_formats: BTreeSet<&str> = formats_props.keys().map(String::as_str).collect();
        assert_eq!(
            schema_formats,
            BTreeSet::from([
                "markdown",
                "html",
                "text",
                "links",
                "images",
                "media",
                "tables",
                "metadata",
                "contacts",
                "passages",
                "per_page_markdown",
                "layout",
                "ocr",
            ]),
            "page_formats schema must expose all thirteen FormatsRequest formats: {formats_props:?}"
        );

        let call_ok = |result: rmcp::model::CallToolResult, label: &str| -> Value {
            assert_ne!(result.is_error, Some(true), "{label} failed: {result:?}");
            let structured = result
                .structured_content
                .clone()
                .unwrap_or_else(|| panic!("{label} missing structuredContent: {result:?}"));
            let text_block = result
                .content
                .first()
                .and_then(|block| block.as_text())
                .map_or_else(
                    || panic!("{label} missing text block: {result:?}"),
                    |text| text.text.as_str(),
                );
            let parsed_text: Value = serde_json::from_str(text_block).unwrap_or_else(|err| {
                panic!("{label} text block is not JSON ({err}): {text_block}")
            });
            assert_eq!(
                parsed_text, structured,
                "{label} JSON text block must match structuredContent"
            );
            structured
        };

        let obj = |value: Value| -> Map<String, Value> {
            match value {
                Value::Object(map) => map,
                other => panic!("expected JSON object arguments, got {other}"),
            }
        };

        // 2. Open and hold a page on the Proving ground's mixed article fixture.
        let run = call_ok(
            client
                .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
                .await
                .expect("run_start"),
            "run_start",
        );
        let run_id = run["run_id"].as_str().expect("run_id").to_owned();

        let session = call_ok(
            client
                .call_tool(
                    CallToolRequestParams::new("run_new_session")
                        .with_arguments(obj(json!({ "run_id": run_id }))),
                )
                .await
                .expect("run_new_session"),
            "run_new_session",
        );
        let session_id = session["session_id"]
            .as_str()
            .expect("session_id")
            .to_owned();

        let page = call_ok(
            client
                .call_tool(
                    CallToolRequestParams::new("session_new_page")
                        .with_arguments(obj(json!({ "session_id": session_id }))),
                )
                .await
                .expect("session_new_page"),
            "session_new_page",
        );
        let page_id = page["page_id"].as_str().expect("page_id").to_owned();

        let _ = call_ok(
            client
                .call_tool(
                    CallToolRequestParams::new("page_goto")
                        .with_arguments(obj(json!({ "page_id": page_id, "url": article_url }))),
                )
                .await
                .expect("page_goto article"),
            "page_goto article",
        );

        // 3. Invoke the single `page_formats` tool on the held page for Markdown
        //    plus text, links, tables, metadata, and main HTML together.
        let multi_raw = call_ok(
            client
                .call_tool(
                    CallToolRequestParams::new("page_formats").with_arguments(obj(json!({
                        "page_id": page_id,
                        "formats": {
                            "markdown": true,
                            "text": true,
                            "links": true,
                            "tables": true,
                            "metadata": true,
                            "html": { "kind": "main" }
                        }
                    }))),
                )
                .await
                .expect("page_formats multi"),
            "page_formats multi",
        );
        let multi_obj = multi_raw.as_object().expect("PageFormats JSON object");
        let multi_keys: BTreeSet<&str> = multi_obj.keys().map(String::as_str).collect();
        assert_eq!(
            multi_keys,
            BTreeSet::from([
                "url",
                "base_url",
                "main_content",
                "markdown",
                "text",
                "links",
                "tables",
                "metadata",
                "html",
            ]),
            "page_formats multi must return only requested formats and omit images/media/contacts: {multi_raw}"
        );

        let multi: PageFormats = serde_json::from_value(multi_raw.clone())
            .expect("page_formats result must deserialize as PageFormats");
        assert_eq!(multi.url, article_url);
        assert_eq!(multi.base_url, article_url);
        assert_eq!(multi.main_content, Some(MainContent::Found));

        let markdown = multi.markdown.as_deref().expect("markdown format present");
        assert!(markdown.contains("# Guide"), "markdown: {markdown}");
        assert!(
            markdown.contains("[reference](https://example.test/ref)"),
            "markdown: {markdown}"
        );
        assert!(markdown.contains("## Install"), "markdown: {markdown}");
        assert!(markdown.contains("`setup`"), "markdown: {markdown}");
        assert!(markdown.contains("./setup --all"), "markdown: {markdown}");
        assert!(markdown.contains("## Options"), "markdown: {markdown}");
        assert!(
            markdown.contains("| Flag | Effect |"),
            "markdown: {markdown}"
        );
        assert!(
            markdown.contains("| --all | everything |"),
            "markdown: {markdown}"
        );

        let text = multi.text.as_deref().expect("text format present");
        assert!(text.contains("Guide"), "text: {text}");
        assert!(text.contains("Short intro"), "text: {text}");
        assert!(text.contains("Download"), "text: {text}");
        assert!(text.contains("everything"), "text: {text}");

        let links = multi.links.as_ref().expect("links format present");
        assert!(
            links.iter().any(
                |link| link.url.as_deref() == Some("https://example.test/ref")
                    && link.text == "reference"
            ),
            "expected resolved reference link: {links:?}"
        );

        let tables = multi.tables.as_ref().expect("tables format present");
        assert_eq!(tables.len(), 1, "tables: {tables:?}");
        assert_eq!(tables[0].header_rows, vec![vec!["Flag", "Effect"]]);
        assert_eq!(tables[0].body_rows, vec![vec!["--all", "everything"]]);

        let metadata = multi.metadata.as_ref().expect("metadata format present");
        assert_eq!(metadata.title.as_deref(), Some("mixed: article"));
        assert_eq!(metadata.lang.as_deref(), Some("en"));

        let html = multi.html.as_deref().expect("html format present");
        assert!(html.contains("Guide"), "html: {html}");
        assert!(html.contains("<table"), "html: {html}");

        assert!(multi.images.is_none());
        assert!(multi.media.is_none());
        assert!(multi.contacts.is_none());

        // 4. Ask the same held page for Markdown alone (`content: "full"`),
        //    proving options work and unrequested formats stay absent.
        let markdown_only_raw = call_ok(
            client
                .call_tool(
                    CallToolRequestParams::new("page_formats").with_arguments(obj(json!({
                        "page_id": page_id,
                        "formats": {
                            "markdown": { "content": "full" }
                        }
                    }))),
                )
                .await
                .expect("page_formats markdown full"),
            "page_formats markdown full",
        );
        let markdown_only_obj = markdown_only_raw
            .as_object()
            .expect("markdown-only JSON object");
        let markdown_only_keys: BTreeSet<&str> =
            markdown_only_obj.keys().map(String::as_str).collect();
        assert_eq!(
            markdown_only_keys,
            BTreeSet::from(["url", "base_url", "markdown"]),
            "page_formats markdown-only must omit main_content and unrequested formats: {markdown_only_raw}"
        );
        let markdown_only: PageFormats =
            serde_json::from_value(markdown_only_raw).expect("PageFormats");
        assert!(
            markdown_only
                .markdown
                .as_deref()
                .is_some_and(|md| md.contains("# Guide") && md.contains("everything")),
            "full markdown missing expected content: {:?}",
            markdown_only.markdown
        );

        // 5. On a page with no main content, `page_formats` still succeeds as a
        //    value (`main_content: "none"`, empty `markdown` and `text`).
        let _ = call_ok(
            client
                .call_tool(
                    CallToolRequestParams::new("page_goto")
                        .with_arguments(obj(json!({ "page_id": page_id, "url": nav_only_url }))),
                )
                .await
                .expect("page_goto nav-only"),
            "page_goto nav-only",
        );
        let empty_raw = call_ok(
            client
                .call_tool(
                    CallToolRequestParams::new("page_formats").with_arguments(obj(json!({
                        "page_id": page_id,
                        "formats": { "markdown": true, "text": true }
                    }))),
                )
                .await
                .expect("page_formats nav-only"),
            "page_formats nav-only",
        );
        let empty: PageFormats = serde_json::from_value(empty_raw).expect("PageFormats");
        assert_eq!(empty.main_content, Some(MainContent::None));
        assert_eq!(empty.markdown.as_deref(), Some(""));
        assert_eq!(empty.text.as_deref(), Some(""));

        // 6. Clean teardown of the Run and MCP client.
        let finished = call_ok(
            client
                .call_tool(
                    CallToolRequestParams::new("run_finish")
                        .with_arguments(obj(json!({ "run_id": run_id }))),
                )
                .await
                .expect("run_finish"),
            "run_finish",
        );
        assert_eq!(finished["lifecycle"], "finished");

        let _ = client.cancel().await;
    });

    // Confirm the real Proving ground served each page exactly once (zero
    // re-fetches across repeated `page_formats` calls on the held page).
    let received = proving_ground
        .received_requests()
        .expect("proving ground received requests");
    let case_targets: Vec<&str> = received
        .of_the_case()
        .map(|req| req.target.as_str())
        .collect();
    assert_eq!(
        case_targets
            .iter()
            .filter(|&&target| target == "/markdown/mixed/article")
            .count(),
        1,
        "Proving ground must record /markdown/mixed/article exactly once: {case_targets:?}"
    );
    assert_eq!(
        case_targets
            .iter()
            .filter(|&&target| target == "/markdown/none/navigation-only")
            .count(),
        1,
        "Proving ground must record /markdown/none/navigation-only exactly once: {case_targets:?}"
    );
}

const CONTINUATION_RECEIVER_HOST: &str = "continuation.test";

fn continuation_test_user_config() -> String {
    format!(
        "egress.private_ranges = [{CONTINUATION_RECEIVER_HOST:?}]\n\
         network.resolve = {{ {CONTINUATION_RECEIVER_HOST:?} = [\"127.0.0.1\"] }}\n\
         mcp.continuation.enabled = true\n\
         mcp.continuation.retention_ms = 60000\n\
         mcp.continuation.max_concurrent_calls = 4\n\
         mcp.continuation.max_retained_bytes = 262144\n\
         mcp.continuation.max_read_bytes = 65536\n\
         mcp.continuation.max_wait_ms = 10000\n"
    )
}

/// Deterministic loopback HTTP receiver for real-engine MCP call continuation
/// tests: counts requests to `/slow` with an atomic counter and holds the
/// response behind a `CancellationToken` gate (zero sleeps).
#[expect(
    clippy::disallowed_types,
    reason = "integration test spawns a local loopback delayed HTTP receiver with atomic hit counter"
)]
struct DelayedHttpReceiver {
    url: String,
    hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    arrived: std::sync::Arc<tokio::sync::Notify>,
    release: tokio_util::sync::CancellationToken,
    shutdown: tokio_util::sync::CancellationToken,
}

#[expect(
    clippy::disallowed_types,
    reason = "integration test spawns a local loopback delayed HTTP receiver with atomic hit counter"
)]
impl DelayedHttpReceiver {
    async fn start() -> Self {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::sync::Notify;
        use tokio_util::sync::CancellationToken;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind delayed continuation receiver");
        let port = listener.local_addr().expect("local_addr").port();
        let url = format!("http://{CONTINUATION_RECEIVER_HOST}:{port}/slow");

        let hits = Arc::new(AtomicUsize::new(0));
        let arrived = Arc::new(Notify::new());
        let release = CancellationToken::new();
        let shutdown = CancellationToken::new();

        let accept_hits = Arc::clone(&hits);
        let accept_arrived = Arc::clone(&arrived);
        let accept_release = release.clone();
        let accept_shutdown = shutdown.clone();

        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = accept_shutdown.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((mut stream, _)) = accepted else {
                    break;
                };
                let conn_hits = Arc::clone(&accept_hits);
                let conn_arrived = Arc::clone(&accept_arrived);
                let conn_release = accept_release.clone();
                let conn_shutdown = accept_shutdown.clone();

                tokio::spawn(async move {
                    let mut req_bytes = Vec::with_capacity(1024);
                    let mut buf = [0u8; 1024];
                    loop {
                        let read_res = tokio::select! {
                            () = conn_shutdown.cancelled() => return,
                            res = stream.read(&mut buf) => res,
                        };
                        match read_res {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                req_bytes.extend_from_slice(&buf[..n]);
                                if req_bytes.windows(4).any(|w| w == b"\r\n\r\n")
                                    || req_bytes.len() >= 16 * 1024
                                {
                                    break;
                                }
                            }
                        }
                    }

                    let req = String::from_utf8_lossy(&req_bytes);
                    let mut first_line = req.lines().next().unwrap_or_default().split_whitespace();
                    let method = first_line.next().unwrap_or_default();
                    let path = first_line.next().unwrap_or_default();

                    if method == "GET" && path == "/slow" {
                        conn_hits.fetch_add(1, Ordering::SeqCst);
                        conn_arrived.notify_waiters();
                        tokio::select! {
                            () = conn_release.cancelled() => {}
                            () = conn_shutdown.cancelled() => return,
                        }
                        let body = "<!doctype html><html><head><title>Continuation Target</title></head><body><h1>Reached Once</h1></body></html>";
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    } else {
                        let response = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    }
                });
            }
        });

        Self {
            url,
            hits,
            arrived,
            release,
            shutdown,
        }
    }

    async fn wait_for_hit(&self) {
        use std::sync::atomic::Ordering;

        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let notified = self.arrived.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.hits.load(Ordering::SeqCst) > 0 {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("delayed HTTP receiver must observe page_goto within 20s");
    }

    fn hit_count(&self) -> usize {
        self.hits.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn release(&self) {
        self.release.cancel();
    }

    fn stop(&self) {
        self.release.cancel();
        self.shutdown.cancel();
    }
}

/// Real-engine stdio MCP call continuation test (spec #4770, issue 4834):
/// verifies `experimental["goodfetch/continuation"]` discovery, `run_start`
/// `use_run_id` refusal, delayed `page_goto` partial + cursor repeat + terminal
/// completion with receiver hit count == 1, and clean `StrictStdout` under
/// `trace` logging.
///
/// Covers: `setting:mcp.continuation.enabled`
#[test]
fn mcp_stdio_continuation_delayed_page_goto_and_strict_stdout_under_trace() {
    use goodfetch_test_support::browser_cache_in_home;

    let env = TestEnv::new();
    env.fail_on_processes_from_home();
    browser_cache_in_home(&env).unwrap();
    env.user_configuration(&continuation_test_user_config());
    env.log_level("trace");

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let receiver = rt.block_on(DelayedHttpReceiver::start());

    let mut command = std::process::Command::new(COLLIE);
    command
        .current_dir(env.folder())
        .env_clear()
        .envs(env.env_os())
        .args(["mcp", "--attached"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let process = env.spawn(&mut command).unwrap();
    let mut stdout = StrictStdout::of(&process)
        .unwrap()
        .within(Duration::from_secs(30));
    let mut stdin = process.child().stdin.take().unwrap();

    let send = |stdin: &mut std::process::ChildStdin, value: &Value| {
        let mut bytes = serde_json::to_vec(value).unwrap();
        bytes.push(b'\n');
        stdin.write_all(&bytes).unwrap();
        stdin.flush().unwrap();
    };
    let read_reply = |stdout: &mut StrictStdout, expected_id: u64, label: &str| -> Value {
        loop {
            let msg = stdout
                .try_next()
                .unwrap_or_else(|err| panic!("{label}: strict stdout violated: {err}"))
                .unwrap_or_else(|| panic!("{label}: unexpected EOF on stdout"));
            if msg.get("id").and_then(Value::as_u64) == Some(expected_id) {
                return msg;
            }
        }
    };

    // 1. initialize: confirm experimental["goodfetch/continuation"] discovery.
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "continuation-stdio-it", "version": "1.0.0" }
            }
        }),
    );
    let init = read_reply(&mut stdout, 1, "initialize");
    let discovery = &init["result"]["capabilities"]["experimental"]["goodfetch/continuation"];
    assert_eq!(discovery["read_tool"], "continuation_read");
    assert_eq!(discovery["cancel_tool"], "continuation_cancel");
    assert!(
        discovery["eligible_tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|t| t == "page_goto")),
        "eligible_tools must advertise page_goto: {discovery}"
    );
    assert_eq!(discovery["limits"]["retention_ms"], 60_000);
    assert_eq!(discovery["limits"]["max_concurrent_calls"], 4);

    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    );

    // 2. Passing `continuation` on `run_start` is refused before execution (`use_run_id`).
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "run_start",
                "arguments": { "continuation": { "wait_ms": 0 } }
            }
        }),
    );
    let refused = read_reply(&mut stdout, 2, "run_start with continuation");
    assert_eq!(refused["result"]["isError"], Value::Bool(true));
    assert_eq!(
        refused["result"]["structuredContent"]["code"],
        "continuation_unsupported"
    );
    assert_eq!(
        refused["result"]["structuredContent"]["reason"],
        "use_run_id"
    );

    // 3. Ordinary `run_start` -> `run_new_session` -> `session_new_page`.
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "run_start", "arguments": {} }
        }),
    );
    let run_reply = read_reply(&mut stdout, 3, "run_start");
    assert_ne!(run_reply["result"]["isError"], Value::Bool(true));
    let run_id = run_reply["result"]["structuredContent"]["run_id"]
        .as_str()
        .expect("run_id")
        .to_owned();

    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "run_new_session",
                "arguments": { "run_id": run_id }
            }
        }),
    );
    let session_reply = read_reply(&mut stdout, 4, "run_new_session");
    assert_ne!(session_reply["result"]["isError"], Value::Bool(true));
    let session_id = session_reply["result"]["structuredContent"]["session_id"]
        .as_str()
        .expect("session_id")
        .to_owned();

    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "session_new_page",
                "arguments": { "session_id": session_id }
            }
        }),
    );
    let page_reply = read_reply(&mut stdout, 5, "session_new_page");
    assert_ne!(page_reply["result"]["isError"], Value::Bool(true));
    let page_id = page_reply["result"]["structuredContent"]["page_id"]
        .as_str()
        .expect("page_id")
        .to_owned();

    // 4. Start delayed `page_goto` with `continuation: { wait_ms: 0 }` -> partial `running` page.
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "page_goto",
                "arguments": {
                    "page_id": page_id,
                    "url": receiver.url,
                    "timeout": 20_000,
                    "continuation": { "wait_ms": 0 }
                }
            }
        }),
    );
    let initial = read_reply(&mut stdout, 6, "delayed page_goto");
    assert_ne!(initial["result"]["isError"], Value::Bool(true), "{initial}");
    let initial_page = &initial["result"]["structuredContent"];
    assert_eq!(initial_page["status"], "running");
    assert_eq!(initial_page["operation"], "page.goto");
    assert_eq!(initial_page["has_more"], Value::Bool(true));
    let continuation_id = initial_page["continuation_id"]
        .as_str()
        .expect("continuation_id")
        .to_owned();
    assert_eq!(continuation_id.len(), 64);
    let expires_at = initial_page["expires_at"]
        .as_str()
        .expect("expires_at")
        .to_owned();

    // Wait deterministically until Chromium hits our receiver, then verify running read.
    rt.block_on(receiver.wait_for_hit());
    assert_eq!(receiver.hit_count(), 1);

    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "continuation_read",
                "arguments": {
                    "continuation_id": continuation_id,
                    "cursor": 0,
                    "wait_ms": 0
                }
            }
        }),
    );
    let mid_read = read_reply(&mut stdout, 7, "continuation_read while running");
    assert_ne!(mid_read["result"]["isError"], Value::Bool(true));
    assert_eq!(mid_read["result"]["structuredContent"]["status"], "running");
    assert_eq!(
        mid_read["result"]["structuredContent"]["expires_at"],
        expires_at
    );

    // 5. Release the HTTP gate and read until terminal completion.
    receiver.release();
    let mut next_id = 8u64;
    let mut cursor = 0u64;
    let (terminal_cursor, completed_page) = loop {
        assert!(
            next_id < 20,
            "continuation_read did not reach completed status within bounded reads"
        );
        send(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": next_id,
                "method": "tools/call",
                "params": {
                    "name": "continuation_read",
                    "arguments": {
                        "continuation_id": continuation_id,
                        "cursor": cursor,
                        "wait_ms": 10_000
                    }
                }
            }),
        );
        let reply = read_reply(&mut stdout, next_id, "continuation_read wait");
        next_id += 1;
        assert_ne!(reply["result"]["isError"], Value::Bool(true), "{reply}");
        let page = reply["result"]["structuredContent"].clone();
        assert_eq!(page["expires_at"], expires_at);
        if page["status"] == "completed" {
            break (cursor, page);
        }
        assert_eq!(page["status"], "running", "unexpected status: {page}");
        cursor = page["next_cursor"].as_u64().expect("next_cursor");
    };
    assert_eq!(completed_page["has_more"], Value::Bool(false));
    assert_eq!(completed_page["cancellation"]["state"], "none");
    assert_eq!(completed_page["result"]["response"]["url"], receiver.url);
    assert_eq!(completed_page["result"]["response"]["status"], 200);

    // 6. Repeat `continuation_read` with the exact same cursor (idempotent, zero replay).
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": next_id,
            "method": "tools/call",
            "params": {
                "name": "continuation_read",
                "arguments": {
                    "continuation_id": continuation_id,
                    "cursor": terminal_cursor,
                    "wait_ms": 0
                }
            }
        }),
    );
    let repeated = read_reply(&mut stdout, next_id, "continuation_read repeat");
    next_id += 1;
    assert_ne!(repeated["result"]["isError"], Value::Bool(true));
    assert_eq!(repeated["result"]["structuredContent"], completed_page);
    assert_eq!(
        receiver.hit_count(),
        1,
        "repeating continuation_read must never replay page_goto"
    );

    // 7. Clean teardown and strict stdout / trace-stderr check.
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": next_id,
            "method": "tools/call",
            "params": {
                "name": "run_finish",
                "arguments": { "run_id": run_id }
            }
        }),
    );
    let finished = read_reply(&mut stdout, next_id, "run_finish");
    assert_ne!(finished["result"]["isError"], Value::Bool(true));

    drop(stdin);
    assert_eq!(
        stdout.try_next().expect("clean EOF on stdout"),
        None,
        "no trailing non-JSON-RPC output on stdout"
    );
    let stderr = stdout.stderr_to_end();
    assert!(
        !stderr.is_empty(),
        "trace logs must go to stderr, never stdout"
    );
    let status = process.child().wait().unwrap();
    assert!(status.success(), "mcp server exited cleanly: {status}");
    receiver.stop();
}

/// Real-engine Streamable HTTP MCP call continuation test (spec #4770, issue
/// 4834): connects 2 concurrent `rmcp` sessions; Session A runs a delayed
/// `page_goto` and repeats `continuation_read` with receiver hit count == 1,
/// while Session B attempting `continuation_read` and `continuation_cancel` on
/// Session A's handle receives `continuation_not_found`.
///
/// Covers: `setting:mcp.continuation.enabled`
#[test]
fn mcp_http_continuation_two_session_isolation_and_single_invocation() {
    use std::io::{BufRead as _, BufReader, Read as _};

    use goodfetch_test_support::browser_cache_in_home;
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;

    let env = TestEnv::new();
    env.fail_on_processes_from_home();
    browser_cache_in_home(&env).unwrap();
    env.user_configuration(&continuation_test_user_config());

    let mut command = std::process::Command::new(COLLIE);
    command
        .current_dir(env.folder())
        .env_clear()
        .envs(env.env_os())
        .args(["mcp", "--http", "127.0.0.1:0", "--attached"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let process = env.spawn(&mut command).unwrap();
    let stdout = process.child().stdout.take().unwrap();
    let stderr = process.child().stderr.take().unwrap();
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        let mut reader = BufReader::new(stderr);
        let _ = reader.read_to_string(&mut buf);
        buf
    });
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let read = reader.read_line(&mut line).unwrap();
    assert!(read > 0, "mcp --http must print startup record on stdout");
    let record: Value = serde_json::from_str(line.trim()).expect("valid JSON startup record");
    let url = record["address"].as_str().expect("address").to_owned();
    let token = record["token"].as_str().expect("token").to_owned();

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let receiver = DelayedHttpReceiver::start().await;

        let obj = |value: Value| -> Map<String, Value> {
            match value {
                Value::Object(map) => map,
                other => panic!("expected JSON object arguments, got {other}"),
            }
        };

        let client_a = ()
            .serve(StreamableHttpClientTransport::with_client(
                reqwest_client(&[]),
                StreamableHttpClientTransportConfig::with_uri(url.clone())
                    .auth_header(token.clone()),
            ))
            .await
            .expect("client A initialized");

        let client_b = ()
            .serve(StreamableHttpClientTransport::with_client(
                reqwest_client(&[]),
                StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
            ))
            .await
            .expect("client B initialized");

        // Session A sets up run -> session -> page.
        let run = client_a
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("run_start");
        assert_ne!(run.is_error, Some(true), "{run:?}");
        let run_id = run.structured_content.unwrap()["run_id"]
            .as_str()
            .expect("run_id")
            .to_owned();

        let session = client_a
            .call_tool(
                CallToolRequestParams::new("run_new_session")
                    .with_arguments(obj(json!({ "run_id": run_id }))),
            )
            .await
            .expect("run_new_session");
        assert_ne!(session.is_error, Some(true), "{session:?}");
        let session_id = session.structured_content.unwrap()["session_id"]
            .as_str()
            .expect("session_id")
            .to_owned();

        let page = client_a
            .call_tool(
                CallToolRequestParams::new("session_new_page")
                    .with_arguments(obj(json!({ "session_id": session_id }))),
            )
            .await
            .expect("session_new_page");
        assert_ne!(page.is_error, Some(true), "{page:?}");
        let page_id = page.structured_content.unwrap()["page_id"]
            .as_str()
            .expect("page_id")
            .to_owned();

        // Session A starts delayed `page_goto` with continuation.
        let started = client_a
            .call_tool(
                CallToolRequestParams::new("page_goto").with_arguments(obj(json!({
                    "page_id": page_id,
                    "url": receiver.url,
                    "timeout": 20_000,
                    "continuation": { "wait_ms": 0 }
                }))),
            )
            .await
            .expect("delayed page_goto over HTTP");
        assert_ne!(started.is_error, Some(true), "{started:?}");
        let initial_page = started
            .structured_content
            .expect("initial ContinuationPage");
        assert_eq!(initial_page["status"], "running");
        let continuation_id = initial_page["continuation_id"]
            .as_str()
            .expect("continuation_id")
            .to_owned();
        let expires_at = initial_page["expires_at"]
            .as_str()
            .expect("expires_at")
            .to_owned();

        // Wait deterministically until Chromium hits our loopback receiver.
        receiver.wait_for_hit().await;
        assert_eq!(receiver.hit_count(), 1);

        // Session B must NOT be able to read or cancel Session A's handle.
        let cross_read = client_b
            .call_tool(
                CallToolRequestParams::new("continuation_read").with_arguments(obj(json!({
                    "continuation_id": continuation_id,
                    "cursor": 0,
                    "wait_ms": 0
                }))),
            )
            .await
            .expect("session B continuation_read");
        assert_eq!(cross_read.is_error, Some(true), "{cross_read:?}");
        assert_eq!(
            cross_read.structured_content.as_ref().unwrap()["code"],
            "continuation_not_found"
        );

        let cross_cancel = client_b
            .call_tool(
                CallToolRequestParams::new("continuation_cancel").with_arguments(obj(json!({
                    "continuation_id": continuation_id,
                    "wait_ms": 0
                }))),
            )
            .await
            .expect("session B continuation_cancel");
        assert_eq!(cross_cancel.is_error, Some(true), "{cross_cancel:?}");
        assert_eq!(
            cross_cancel.structured_content.as_ref().unwrap()["code"],
            "continuation_not_found"
        );

        // Release HTTP gate and verify Session A completes unaffected.
        receiver.release();
        let mut cursor = 0u64;
        let mut reads = 0u32;
        let (terminal_cursor, completed_page) = loop {
            assert!(
                reads < 12,
                "session A continuation_read did not reach completed status"
            );
            reads += 1;
            let res = client_a
                .call_tool(
                    CallToolRequestParams::new("continuation_read").with_arguments(obj(json!({
                        "continuation_id": continuation_id,
                        "cursor": cursor,
                        "wait_ms": 10_000
                    }))),
                )
                .await
                .expect("session A continuation_read");
            assert_ne!(res.is_error, Some(true), "{res:?}");
            let page = res.structured_content.expect("ContinuationPage");
            assert_eq!(page["expires_at"], expires_at);
            if page["status"] == "completed" {
                break (cursor, page);
            }
            assert_eq!(page["status"], "running", "unexpected status: {page}");
            cursor = page["next_cursor"].as_u64().expect("next_cursor");
        };
        assert_eq!(completed_page["has_more"], Value::Bool(false));
        assert_eq!(completed_page["cancellation"]["state"], "none");
        assert_eq!(completed_page["result"]["response"]["url"], receiver.url);
        assert_eq!(completed_page["result"]["response"]["status"], 200);

        // Session A repeats the same cursor -> identical page, still 1 receiver hit.
        let repeated = client_a
            .call_tool(
                CallToolRequestParams::new("continuation_read").with_arguments(obj(json!({
                    "continuation_id": continuation_id,
                    "cursor": terminal_cursor,
                    "wait_ms": 0
                }))),
            )
            .await
            .expect("session A continuation_read repeat");
        assert_ne!(repeated.is_error, Some(true), "{repeated:?}");
        assert_eq!(repeated.structured_content.unwrap(), completed_page);
        assert_eq!(
            receiver.hit_count(),
            1,
            "repeating continuation_read over HTTP must never replay page_goto"
        );

        let finished = client_a
            .call_tool(
                CallToolRequestParams::new("run_finish")
                    .with_arguments(obj(json!({ "run_id": run_id }))),
            )
            .await
            .expect("session A run_finish");
        assert_ne!(finished.is_error, Some(true), "{finished:?}");

        let _ = client_a.cancel().await;
        let _ = client_b.cancel().await;
        receiver.stop();
    });

    let _ = process.child().kill();
    let _ = process.child().wait();
    let _ = stderr_thread.join();
}

struct SubprotocolCheck(String);

impl tungstenite::handshake::server::Callback for SubprotocolCheck {
    fn on_request(
        self,
        req: &tungstenite::handshake::server::Request,
        mut resp: tungstenite::handshake::server::Response,
    ) -> Result<
        tungstenite::handshake::server::Response,
        tungstenite::handshake::server::ErrorResponse,
    > {
        let offered = req
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert_eq!(offered, self.0);
        resp.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            tungstenite::http::HeaderValue::from_str(&self.0).unwrap(),
        );
        Ok(resp)
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "scripted Daemon Group member stand-in in E2E MCP redirect test (ADR 0060)"
)]
#[test]
fn mcp_daemon_follows_run_moved_over_tls_websocket_honoring_ca_and_connect_timeout() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use goodfetch_protocol::catalog::PROTOCOL_VERSION;
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

    let env = TestEnv::new();
    let token = "e2e-mcp-redirect-token-9f3a1c";

    // Generate self-signed cert for `localhost` (written as SSL_CERT_FILE PEM).
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let ca_pem_path = env.folder().join("redirect-ca.pem");
    std::fs::write(&ca_pem_path, cert.pem()).unwrap();

    let server_tls = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            goodfetch_test_support::ring_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .unwrap(),
    );

    // Project file setting `timeout.connect = 300` ms so the hanging target times out fast.
    let project_dir = env.folder().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    std::fs::write(
        project_dir.join("goodfetch.toml"),
        "version = \"0.1\"\n\n[settings.timeout]\nconnect = 300\n",
    )
    .unwrap();

    // 1. Silent hanging loopback TCP listener (accepts socket, never completes WebSocket upgrade).
    let silent_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let silent_port = silent_listener.local_addr().unwrap().port();
    let stop_silent = Arc::new(AtomicBool::new(false));
    let stop_silent_thread = Arc::clone(&stop_silent);
    silent_listener.set_nonblocking(true).unwrap();
    let silent_thread = std::thread::spawn(move || {
        let mut held = Vec::new();
        while !stop_silent_thread.load(Ordering::Acquire) {
            if let Ok((stream, _)) = silent_listener.accept() {
                held.push(stream);
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        drop(held);
    });

    // 2. Target scripted TLS WebSocket Group member.
    let target_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let target_port = target_listener.local_addr().unwrap().port();
    let target_tls = Arc::clone(&server_tls);
    let expected_subproto = PROTOCOL_VERSION.websocket_subprotocol();
    let target_thread = std::thread::spawn(move || {
        let (tcp, _) = target_listener.accept().unwrap();
        let conn = rustls::ServerConnection::new(target_tls).unwrap();
        let tls_stream = rustls::StreamOwned::new(conn, tcp);
        let subproto = expected_subproto.clone();
        let mut ws = tungstenite::accept_hdr(tls_stream, SubprotocolCheck(subproto))
            .expect("TLS WebSocket handshake accepted");

        let read_ws_json = |ws: &mut tungstenite::WebSocket<_>| -> Value {
            loop {
                match ws.read().unwrap() {
                    tungstenite::Message::Text(text) => {
                        return serde_json::from_str(text.as_str()).unwrap();
                    }
                    tungstenite::Message::Ping(payload) => {
                        ws.send(tungstenite::Message::Pong(payload)).unwrap();
                    }
                    other => panic!("unexpected WS frame: {other:?}"),
                }
            }
        };

        let hello = read_ws_json(&mut ws);
        assert_eq!(hello["id"], 1);
        assert_eq!(hello["method"], "hello");
        assert_eq!(hello["params"]["surface"], "mcp");
        assert_eq!(hello["params"]["token"], token);
        assert_eq!(hello["params"]["log_level"], "warn");
        ws.send(tungstenite::Message::text(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": "0.1.0",
                    "engine_instance": "scripted-tls-ws-target",
                    "max_calls_in_flight": 8,
                    "timeouts": []
                }
            })
            .to_string(),
        ))
        .unwrap();

        let call = loop {
            let msg = read_ws_json(&mut ws);
            if msg["method"] == "events.subscribe" || msg["method"] == "$/credit" {
                continue;
            }
            break msg;
        };
        assert_eq!(call["id"], 3);
        assert_eq!(call["method"], "run.report");
        assert_eq!(call["params"]["run_id"], "run-tls-redirect");
        ws.send(tungstenite::Message::text(
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "result": {
                    "run_id": "run-tls-redirect",
                    "owner": "tls-ws-target"
                }
            })
            .to_string(),
        ))
        .unwrap();
    });

    // 3. Primary scripted TLS Daemon (newline-delimited JSON-RPC over TLS).
    let primary_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let primary_port = primary_listener.local_addr().unwrap().port();
    let primary_tls = Arc::clone(&server_tls);
    let target_url = format!("wss://localhost:{target_port}");
    let silent_url = format!("ws://127.0.0.1:{silent_port}");
    let primary_thread = std::thread::spawn(move || {
        let (tcp, _) = primary_listener.accept().unwrap();
        let conn = rustls::ServerConnection::new(primary_tls).unwrap();
        let tls_stream = rustls::StreamOwned::new(conn, tcp);
        let mut reader = BufReader::new(tls_stream);

        let write_json = |reader: &mut BufReader<
            rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream>,
        >,
                          value: &Value| {
            let mut bytes = serde_json::to_vec(value).unwrap();
            bytes.push(b'\n');
            reader.get_mut().write_all(&bytes).unwrap();
            reader.get_mut().flush().unwrap();
        };

        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).unwrap_or(0);
            if n == 0 {
                break;
            }
            let msg: Value = serde_json::from_str(line.trim()).unwrap();
            let method = msg["method"].as_str().unwrap_or_default();
            if method == "hello" {
                assert_eq!(msg["params"]["token"], token);
                write_json(
                    &mut reader,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": {
                            "protocol_version": "0.1",
                            "product": "collie",
                            "product_version": "0.1.0",
                            "engine_instance": "scripted-tls-primary",
                            "max_calls_in_flight": 8,
                            "timeouts": []
                        }
                    }),
                );
            } else if method == "run.report" {
                let run_id = msg["params"]["run_id"].as_str().unwrap_or_default();
                let redirect_to = if run_id == "run-tls-redirect" {
                    target_url.as_str()
                } else {
                    silent_url.as_str()
                };
                let mut details = Map::new();
                details.insert("run_id".to_owned(), json!(run_id));
                details.insert("advertise_url".to_owned(), json!(redirect_to));
                let err = goodfetch_protocol::jsonrpc::ErrorObject::from_definition(
                    &goodfetch_protocol::group::RUN_MOVED,
                    "Run moved to another Group member.".to_owned(),
                    details,
                );
                write_json(
                    &mut reader,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "error": err
                    }),
                );
            }
        }
    });

    // Launch real `goodfetch-collie mcp --daemon` over stdio pointed at primary TLS Daemon.
    let mut command = std::process::Command::new(COLLIE);
    command
        .env_clear()
        .envs(env.env_os())
        .env("GOODFETCH_URL", format!("wss://localhost:{primary_port}"))
        .env("GOODFETCH_TOKEN", token)
        .env("SSL_CERT_FILE", &ca_pem_path)
        .current_dir(&project_dir)
        .args(["mcp", "--daemon"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let process = env.spawn(&mut command).unwrap();
    let mut stdout = StrictStdout::of(&process)
        .unwrap()
        .within(Duration::from_secs(15));
    let mut stdin = process.child().stdin.take().unwrap();

    let send = |stdin: &mut std::process::ChildStdin, value: &Value| {
        let mut bytes = serde_json::to_vec(value).unwrap();
        bytes.push(b'\n');
        stdin.write_all(&bytes).unwrap();
        stdin.flush().unwrap();
    };

    // Initialize MCP session.
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "redirect-e2e-test", "version": "1.0.0" }
            }
        }),
    );
    let init = stdout.try_next().unwrap().expect("initialize reply");
    assert_eq!(init["id"], 1);
    send(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );

    // Call 1: redirects over TLS WebSocket honoring SSL_CERT_FILE (ca_file).
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "run_report",
                "arguments": { "run_id": "run-tls-redirect" }
            }
        }),
    );
    let redirected = stdout.try_next().unwrap().expect("redirected reply");
    assert_eq!(redirected["id"], 2);
    assert_ne!(
        redirected["result"]["isError"],
        Value::Bool(true),
        "{redirected}"
    );
    assert_eq!(
        redirected["result"]["structuredContent"]["owner"],
        "tls-ws-target"
    );

    // Call 2: redirects to hanging listener -> honors goodfetch.toml timeout.connect (300ms).
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "run_report",
                "arguments": { "run_id": "run-connect-timeout" }
            }
        }),
    );
    let timed_out = stdout
        .within(Duration::from_secs(5))
        .try_next()
        .unwrap()
        .expect("deadline_exceeded reply");
    assert_eq!(timed_out["id"], 3);
    assert_eq!(
        timed_out["result"]["isError"],
        Value::Bool(true),
        "{timed_out}"
    );
    assert_eq!(
        timed_out["result"]["structuredContent"]["code"],
        "deadline_exceeded"
    );

    drop(stdin);
    let status = process.child().wait().unwrap();
    assert!(status.success(), "mcp --daemon exited cleanly: {status}");

    stop_silent.store(true, Ordering::Release);
    target_thread.join().unwrap();
    primary_thread.join().unwrap();
    silent_thread.join().unwrap();
}

/// Writes one newline-delimited JSON-RPC object onto `stream`.
fn write_json_line(stream: &mut impl std::io::Write, value: &Value) {
    let mut bytes = serde_json::to_vec(value).unwrap();
    bytes.push(b'\n');
    stream.write_all(&bytes).unwrap();
    stream.flush().unwrap();
}

/// Runs `goodfetch-collie mcp` stdio `initialize` + `run_start` and returns
/// `(run_id, stderr_text)` after closing stdin cleanly.
fn run_stdio_init_and_start(
    env: &TestEnv,
    args: &[&str],
    extra_env: &[(&str, &str)],
    cwd: Option<&std::path::Path>,
) -> (String, String) {
    let mut command = std::process::Command::new(COLLIE);
    command
        .env_clear()
        .envs(env.env_os())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in extra_env {
        command.env(key, value);
    }
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    let process = env.spawn(&mut command).unwrap();
    let mut stdout = StrictStdout::of(&process)
        .unwrap()
        .within(Duration::from_secs(15));
    let mut stdin = process.child().stdin.take().unwrap();

    write_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "mcp-discovery-it", "version": "1.0.0" }
            }
        }),
    );
    let init = stdout.try_next().unwrap().expect("initialize reply");
    assert_eq!(init["id"], 1);
    write_json_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );
    write_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "run_start", "arguments": {} }
        }),
    );
    let started = stdout.try_next().unwrap().expect("run_start reply");
    assert_eq!(started["id"], 2);
    assert_ne!(started["result"]["isError"], Value::Bool(true), "{started}");
    let run_id = started["result"]["structuredContent"]["run_id"]
        .as_str()
        .expect("run_id returned")
        .to_owned();

    drop(stdin);
    let _ = stdout.try_next().unwrap();
    let stderr = stdout.stderr_to_end();
    let status = process.child().wait().unwrap();
    assert!(
        status.success(),
        "mcp stdio exited cleanly: {status}\n{stderr}"
    );
    (run_id, stderr)
}

/// Runs `goodfetch-collie mcp --http 127.0.0.1:0 ...`, executes one `rmcp`
/// `run_start` call, shuts down gracefully, and returns `(run_id, stderr)`.
fn run_http_start_and_stop(
    env: &TestEnv,
    args: &[&str],
    cwd: Option<&std::path::Path>,
) -> (String, String) {
    use std::io::Read as _;

    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;

    let mut command = std::process::Command::new(COLLIE);
    command
        .env_clear()
        .envs(env.env_os())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    let process = env.spawn(&mut command).unwrap();
    let mut stdout = BufReader::new(process.child().stdout.take().unwrap());
    let stderr = process.child().stderr.take().unwrap();
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        let mut reader = BufReader::new(stderr);
        let _ = reader.read_to_string(&mut buf);
        buf
    });
    let mut line = String::new();
    let read = stdout.read_line(&mut line).unwrap();
    assert!(
        read > 0,
        "mcp --http must print startup record (stderr: {})",
        stderr_thread.join().unwrap_or_default()
    );
    let startup: Value = serde_json::from_str(line.trim()).unwrap();
    let url = startup["address"].as_str().unwrap().to_owned();
    let token = startup["token"].as_str().unwrap().to_owned();

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let run_id = rt.block_on(async {
        let client = ()
            .serve(StreamableHttpClientTransport::with_client(
                reqwest_client(&[]),
                StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
            ))
            .await
            .expect("rmcp http initialized");
        let started = client
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("run_start over HTTP");
        assert_ne!(started.is_error, Some(true), "{started:?}");
        let run_id = started
            .structured_content
            .as_ref()
            .and_then(|v| v["run_id"].as_str())
            .expect("run_id")
            .to_owned();
        let _ = client.cancel().await;
        run_id
    });

    #[cfg(unix)]
    process.terminate().expect("signal mcp --http with SIGTERM");
    #[cfg(windows)]
    process
        .interrupt()
        .expect("signal mcp --http with CTRL_BREAK_EVENT");
    let status = process
        .wait_within(Duration::from_secs(15))
        .expect("wait for mcp --http shutdown")
        .expect("mcp --http exited within 15s");
    let stderr_text = stderr_thread.join().unwrap_or_default();
    assert!(
        status.success(),
        "mcp --http exited cleanly: {status}\n{stderr_text}"
    );
    (run_id, stderr_text)
}

#[rstest]
#[case::unreadable_utf8("unreadable-utf8", &[0xff, 0xfe, 0x00], "setting_invalid")]
#[case::malformed_toml("malformed-toml", b"not = [valid toml", "setting_invalid")]
#[case::unsupported_format_version(
    "unsupported-format-version",
    b"version = \"99.0\"\n\n[settings.timeout]\nconnect = 500\n",
    "format_version_unsupported"
)]
#[case::zero_connect_timeout(
    "zero-connect-timeout",
    b"version = \"0.1\"\n\n[settings.timeout]\nconnect = 0\n",
    "setting_invalid"
)]
#[case::non_integer_connect_timeout(
    "non-integer-connect-timeout",
    b"version = \"0.1\"\n\n[settings.timeout]\nconnect = \"fast\"\n",
    "setting_invalid"
)]
fn mcp_stdio_rejects_invalid_project_goodfetch_toml_and_connect_timeout(
    #[case] label: &str,
    #[case] contents: &[u8],
    #[case] expected_code: &str,
) {
    let env = TestEnv::new();
    let project_dir = env.folder().join(label);
    std::fs::create_dir_all(&project_dir).unwrap();
    std::fs::write(project_dir.join("goodfetch.toml"), contents).unwrap();

    let output = std::process::Command::new(COLLIE)
        .env_clear()
        .envs(env.env_os())
        .current_dir(&project_dir)
        .args(["mcp", "--attached"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "stdio case {label} must fail: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "stdio case {label} must write nothing to stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(expected_code),
        "stdio case {label} expected {expected_code} in stderr: {stderr}"
    );
}

#[test]
fn mcp_http_rejects_invalid_project_connect_timeout_before_binding() {
    let env = TestEnv::new();
    let project_dir = env.folder().join("http-zero-timeout");
    std::fs::create_dir_all(&project_dir).unwrap();
    std::fs::write(
        project_dir.join("goodfetch.toml"),
        "version = \"0.1\"\n\n[settings.timeout]\nconnect = 0\n",
    )
    .unwrap();
    let http_out = std::process::Command::new(COLLIE)
        .env_clear()
        .envs(env.env_os())
        .current_dir(&project_dir)
        .args(["mcp", "--http", "127.0.0.1:0", "--attached"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!http_out.status.success());
    assert_eq!(http_out.stdout, b"");
    assert!(
        String::from_utf8_lossy(&http_out.stderr).contains("setting_invalid"),
        "stderr: {}",
        String::from_utf8_lossy(&http_out.stderr)
    );
}

#[rstest]
#[case::stdio(&["mcp"])]
#[case::http(&["mcp", "--http", "127.0.0.1:0"])]
fn mcp_auto_fails_closed_on_malformed_goodfetch_url(#[case] args: &[&str]) {
    let env = TestEnv::new();
    let output = std::process::Command::new(COLLIE)
        .env_clear()
        .envs(env.env_os())
        .env("GOODFETCH_URL", "http://127.0.0.1:7878")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success(), "args={args:?}");
    assert!(output.stdout.is_empty(), "args={args:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("setting_invalid"),
        "args={args:?} stderr={stderr}"
    );
}

#[test]
fn mcp_auto_fails_closed_on_missing_goodfetch_token() {
    let env = TestEnv::new();
    let missing_token = std::process::Command::new(COLLIE)
        .env_clear()
        .envs(env.env_os())
        .env("GOODFETCH_URL", "ws://127.0.0.1:7878")
        .args(["mcp"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!missing_token.status.success());
    assert_eq!(missing_token.stdout, b"");
    let stderr = String::from_utf8_lossy(&missing_token.stderr);
    assert!(
        stderr.contains("setting_invalid") && stderr.contains("GOODFETCH_TOKEN"),
        "stderr={stderr}"
    );
}

#[rstest]
#[case::stdio(&["mcp"])]
#[case::http(&["mcp", "--http", "127.0.0.1:0"])]
fn mcp_auto_fails_closed_on_unreadable_local_daemon_runtime_file(#[case] args: &[&str]) {
    let env = TestEnv::new();
    std::fs::create_dir_all(crate::daemon::runtime_file(&env)).unwrap();
    let output = std::process::Command::new(COLLIE)
        .env_clear()
        .envs(env.env_os())
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(8), "args={args:?}");
    assert!(output.stdout.is_empty(), "args={args:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("daemon_unreachable"),
        "args={args:?} stderr={stderr}"
    );
}

#[expect(
    clippy::disallowed_types,
    reason = "loopback TCP listener reserves a closed port to test unreachable remote Daemon"
)]
#[test]
fn mcp_auto_fails_closed_on_unreachable_remote_daemon() {
    let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);
    let env = TestEnv::new();
    let unreachable_out = std::process::Command::new(COLLIE)
        .env_clear()
        .envs(env.env_os())
        .env("GOODFETCH_URL", format!("ws://127.0.0.1:{closed_port}"))
        .env("GOODFETCH_TOKEN", "remote-unreachable-tok")
        .args(["mcp"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(unreachable_out.status.code(), Some(8));
    assert_eq!(unreachable_out.stdout, b"");
    let stderr = String::from_utf8_lossy(&unreachable_out.stderr);
    assert!(stderr.contains("daemon_unreachable"), "stderr={stderr}");
}

#[rstest]
#[case::stdio(&["mcp"])]
#[case::http(&["mcp", "--http", "127.0.0.1:0"])]
fn mcp_auto_fails_closed_on_refusing_remote_daemon(#[case] args: &[&str]) {
    #[expect(
        clippy::disallowed_types,
        reason = "loopback TCP listener simulates a refusing remote Daemon"
    )]
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let remote_port = listener.local_addr().unwrap().port();
    let server_thread = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        let msg: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(msg["method"], "hello");
        assert_eq!(msg["params"]["token"], "remote-refuse-tok");
        write_json_line(
            &mut stream,
            &json!({
                "jsonrpc": "2.0",
                "id": msg["id"],
                "error": {
                    "code": -32000,
                    "message": "remote Daemon refused protocol version",
                    "data": {
                        "code": "protocol_version_unsupported",
                        "retryable": false,
                        "handover": false,
                        "fix": "Upgrade the remote Daemon."
                    }
                }
            }),
        );
    });

    let env = TestEnv::new();
    let output = std::process::Command::new(COLLIE)
        .env_clear()
        .envs(env.env_os())
        .env("GOODFETCH_URL", format!("ws://127.0.0.1:{remote_port}"))
        .env("GOODFETCH_TOKEN", "remote-refuse-tok")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    server_thread.join().unwrap();
    assert!(!output.status.success(), "args={args:?}");
    assert!(output.stdout.is_empty(), "args={args:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("protocol_version_unsupported"),
        "args={args:?} stderr={stderr}"
    );
}

#[rstest]
#[case::stdio(&["mcp"])]
#[case::http(&["mcp", "--http", "127.0.0.1:0"])]
fn mcp_auto_fails_closed_when_active_local_daemon_drops_hello(#[case] args: &[&str]) {
    use goodfetch_engine::daemon::files::DaemonFiles;
    use goodfetch_engine::home::Home;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::daemon::{DaemonEndpoint, DaemonRuntimeFile, DaemonToken};

    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let env = TestEnv::new();
    let home = Home::new(env.home().to_owned());
    let files = DaemonFiles::of(&home, &version);
    let _serving_lock = files.serving_lock().unwrap();
    #[expect(
        clippy::disallowed_types,
        reason = "loopback TCP listener simulates an active local Daemon that drops hello"
    )]
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    files
        .publish(&DaemonRuntimeFile {
            version,
            pid: 10_099,
            endpoint: DaemonEndpoint::Tcp(addr),
            token: DaemonToken::new("active-drop-tok"),
        })
        .unwrap();

    let dropper = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
        // Close immediately without answering hello while serving_lock remains held.
    });

    let output = std::process::Command::new(COLLIE)
        .env_clear()
        .envs(env.env_os())
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    dropper.join().unwrap();

    assert_eq!(
        output.status.code(),
        Some(8),
        "active local Daemon dropping hello under Auto must fail closed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty(), "args={args:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("daemon_unreachable") && stderr.contains("daemon restart"),
        "args={args:?} stderr={stderr}"
    );
}

#[expect(
    clippy::disallowed_types,
    reason = "loopback TCP listener acts as a scripted refusing local Daemon"
)]
fn spawn_local_refusing_daemon(
    env: &TestEnv,
) -> (
    goodfetch_engine::daemon::files::FileLock,
    std::thread::JoinHandle<()>,
) {
    use goodfetch_engine::daemon::files::DaemonFiles;
    use goodfetch_engine::home::Home;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::daemon::{DaemonEndpoint, DaemonRuntimeFile, DaemonToken};

    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let home = Home::new(env.home().to_owned());
    let files = DaemonFiles::of(&home, &version);
    let serving_lock = files.serving_lock().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    files
        .publish(&DaemonRuntimeFile {
            version,
            pid: 10_001,
            endpoint: DaemonEndpoint::Tcp(addr),
            token: DaemonToken::new("local-refuse-tok"),
        })
        .unwrap();

    let refuser = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        let msg: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(msg["method"], "hello");
        assert_eq!(msg["params"]["token"], "local-refuse-tok");
        write_json_line(
            &mut stream,
            &json!({
                "jsonrpc": "2.0",
                "id": msg["id"],
                "error": {
                    "code": -32000,
                    "message": "local Daemon refused protocol version",
                    "data": {
                        "code": "protocol_version_unsupported",
                        "retryable": false,
                        "handover": false,
                        "fix": "Upgrade the Daemon."
                    }
                }
            }),
        );
    });
    (serving_lock, refuser)
}

#[rstest]
#[case::stdio(&["mcp", "--daemon"])]
#[case::http(&["mcp", "--http", "127.0.0.1:0", "--daemon"])]
fn mcp_daemon_refusal_exits_daemon_refused_with_restart_fix(#[case] args: &[&str]) {
    let env = TestEnv::new();
    let (_serving_lock, refuser) = spawn_local_refusing_daemon(&env);

    let output = std::process::Command::new(COLLIE)
        .env_clear()
        .envs(env.env_os())
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    refuser.join().unwrap();

    assert_eq!(
        output.status.code(),
        Some(11),
        "args={args:?} stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty(), "args={args:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("protocol_version_unsupported") && stderr.contains("daemon restart"),
        "args={args:?} stderr={stderr}"
    );
}

#[rstest]
#[case::stdio(false)]
#[case::http(true)]
fn mcp_auto_local_non_handover_refusal_warns_with_fix_and_falls_back_in_process(
    #[case] is_http: bool,
) {
    let env = TestEnv::new();
    let (_serving_lock, refuser) = spawn_local_refusing_daemon(&env);

    let (run_id, stderr) = if is_http {
        run_http_start_and_stop(&env, &["mcp", "--http", "127.0.0.1:0"], None)
    } else {
        run_stdio_init_and_start(&env, &["mcp"], &[], None)
    };
    refuser.join().unwrap();

    assert_ne!(run_id, "");
    assert!(
        stderr.contains("protocol_version_unsupported") && stderr.contains("daemon restart"),
        "Auto fallback must warn with cause and fix: {stderr}"
    );
}

#[expect(
    clippy::disallowed_types,
    reason = "loopback TCP listener simulates a hanging Daemon for connect_timeout verification"
)]
#[test]
fn mcp_http_daemon_probe_times_out_within_project_connect_timeout() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use goodfetch_engine::daemon::files::DaemonFiles;
    use goodfetch_engine::home::Home;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::daemon::{DaemonEndpoint, DaemonRuntimeFile, DaemonToken};

    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let env = TestEnv::new();
    let project_dir = env.folder().join("probe-timeout");
    std::fs::create_dir_all(&project_dir).unwrap();
    std::fs::write(
        project_dir.join("goodfetch.toml"),
        "version = \"0.1\"\n\n[settings.timeout]\nconnect = 250\n",
    )
    .unwrap();
    let home = Home::new(env.home().to_owned());
    let files = DaemonFiles::of(&home, &version);
    let _serving_lock = files.serving_lock().unwrap();
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = silent.local_addr().unwrap();
    files
        .publish(&DaemonRuntimeFile {
            version,
            pid: 10_002,
            endpoint: DaemonEndpoint::Tcp(addr),
            token: DaemonToken::new("silent-tok"),
        })
        .unwrap();
    let stop_silent = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop_silent);
    silent.set_nonblocking(true).unwrap();
    let silent_thread = std::thread::spawn(move || {
        let mut held = Vec::new();
        while !stop_flag.load(Ordering::Acquire) {
            if let Ok((stream, _)) = silent.accept() {
                held.push(stream);
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        drop(held);
    });

    let output = std::process::Command::new(COLLIE)
        .env_clear()
        .envs(env.env_os())
        .current_dir(&project_dir)
        .args(["mcp", "--http", "127.0.0.1:0", "--daemon"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    stop_silent.store(true, Ordering::Release);
    silent_thread.join().unwrap();

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("deadline_exceeded"), "stderr={stderr}");
}

#[rstest]
#[case::stdio(false, 11_111_u32, 22_222_u32, "run-after-stdio-handover")]
#[case::http(true, 33_333_u32, 44_444_u32, "run-after-http-handover")]
fn mcp_follows_local_adr_0098_handover_to_replacement_pick(
    #[case] is_http: bool,
    #[case] old_pid: u32,
    #[case] new_pid: u32,
    #[case] expected_run_id: &str,
) {
    use goodfetch_engine::daemon::files::DaemonFiles;
    use goodfetch_engine::home::Home;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::daemon::{DaemonEndpoint, DaemonRuntimeFile, DaemonToken};

    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let env = TestEnv::new();
    let home = Home::new(env.home().to_owned());
    let files = DaemonFiles::of(&home, &version);
    let _serving_lock = files.serving_lock().unwrap();
    #[expect(
        clippy::disallowed_types,
        reason = "loopback TCP listeners simulate handing-over and replacement Daemons for ADR 0098"
    )]
    let (old_listener, new_listener) = (
        std::net::TcpListener::bind("127.0.0.1:0").unwrap(),
        std::net::TcpListener::bind("127.0.0.1:0").unwrap(),
    );
    let old_addr = old_listener.local_addr().unwrap();
    let new_addr = new_listener.local_addr().unwrap();
    files
        .publish(&DaemonRuntimeFile {
            version: version.clone(),
            pid: old_pid,
            endpoint: DaemonEndpoint::Tcp(old_addr),
            token: DaemonToken::new("old-handover-tok"),
        })
        .unwrap();

    let handover_home = home.clone();
    let handover_version = version;
    let run_id_reply = expected_run_id.to_owned();
    let daemon_thread = std::thread::spawn(move || {
        let (mut old_stream, _) = old_listener.accept().unwrap();
        let mut old_reader = BufReader::new(old_stream.try_clone().unwrap());
        let mut line = String::new();
        assert!(old_reader.read_line(&mut line).unwrap() > 0);
        let hello: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(hello["method"], "hello");
        assert_eq!(hello["params"]["token"], "old-handover-tok");
        write_json_line(
            &mut old_stream,
            &json!({
                "jsonrpc": "2.0",
                "id": hello["id"],
                "error": {
                    "code": -32000,
                    "message": "idle Daemon handing over to pick",
                    "data": {
                        "code": "protocol_version_unsupported",
                        "retryable": false,
                        "handover": true,
                        "fix": "Wait for replacement."
                    }
                }
            }),
        );
        drop(old_stream);

        DaemonFiles::of(&handover_home, &handover_version)
            .publish(&DaemonRuntimeFile {
                version: handover_version.clone(),
                pid: new_pid,
                endpoint: DaemonEndpoint::Tcp(new_addr),
                token: DaemonToken::new("new-handover-tok"),
            })
            .unwrap();

        let (mut new_stream, _) = new_listener.accept().unwrap();
        let mut new_reader = BufReader::new(new_stream.try_clone().unwrap());
        let mut next = String::new();
        loop {
            next.clear();
            let n = new_reader.read_line(&mut next).unwrap_or(0);
            if n == 0 {
                break;
            }
            let msg: Value = serde_json::from_str(next.trim()).unwrap();
            match msg["method"].as_str().unwrap_or_default() {
                "hello" => {
                    assert_eq!(msg["params"]["token"], "new-handover-tok");
                    write_json_line(
                        &mut new_stream,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": {
                                "protocol_version": "0.1",
                                "product": "collie",
                                "product_version": env!("CARGO_PKG_VERSION"),
                                "engine_instance": "replacement-handover-pick",
                                "max_calls_in_flight": 8,
                                "timeouts": []
                            }
                        }),
                    );
                }
                "run.start" => {
                    write_json_line(
                        &mut new_stream,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": { "run_id": run_id_reply }
                        }),
                    );
                }
                _ => {}
            }
        }
    });

    let run_id = if is_http {
        let (id, _) =
            run_http_start_and_stop(&env, &["mcp", "--http", "127.0.0.1:0", "--daemon"], None);
        id
    } else {
        let (id, _) = run_stdio_init_and_start(&env, &["mcp", "--daemon"], &[], None);
        id
    };
    daemon_thread.join().unwrap();
    assert_eq!(run_id, expected_run_id);
}

fn spawn_initialized_stdio_mcp(
    env: &TestEnv,
    args: &[&str],
) -> (
    goodfetch_test_support::Process,
    std::process::ChildStdin,
    StrictStdout,
) {
    let mut command = std::process::Command::new(COLLIE);
    command
        .env_clear()
        .envs(env.env_os())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let process = env.spawn(&mut command).unwrap();
    let mut stdout = StrictStdout::of(&process)
        .unwrap()
        .within(Duration::from_secs(30));
    let mut stdin = process.child().stdin.take().unwrap();
    write_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "mcp-reconnect-it", "version": "1.0.0" }
            }
        }),
    );
    let init = stdout.try_next().unwrap().expect("initialize reply");
    assert_eq!(init["id"], 1);
    write_json_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );
    (process, stdin, stdout)
}

#[test]
fn mcp_stdio_reconnects_after_local_daemon_restart_and_auto_never_falls_back_in_process() {
    use goodfetch_engine::daemon::files::DaemonFiles;
    use goodfetch_engine::home::Home;
    use goodfetch_protocol::connection::ProductVersion;

    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let env = TestEnv::new();
    let _stop = crate::daemon::StopsTheDaemon::of(&env, COLLIE);
    let home = Home::new(env.home().to_owned());
    let files = DaemonFiles::of(&home, &version);

    // 1. Start local Daemon 1 and capture its initial runtime file (32-byte token + PID).
    crate::daemon::json_of(COLLIE.as_ref(), &env, &["daemon", "start", "--json"]);
    let rt1 = files.running().unwrap().expect("daemon 1 running");
    assert!(
        rt1.token.expose().len() >= 32,
        "expected per-launch 32-byte Daemon token"
    );

    // 2. Start `goodfetch-collie mcp --daemon` over stdio and run a tool call on Daemon 1.
    let (proc_daemon, mut stdin_d, mut stdout_d) =
        spawn_initialized_stdio_mcp(&env, &["mcp", "--daemon"]);
    write_json_line(
        &mut stdin_d,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "run_start", "arguments": {} }
        }),
    );
    let reply1 = stdout_d.try_next().unwrap().expect("run_start 1");
    assert_eq!(reply1["id"], 2);
    assert_ne!(reply1["result"]["isError"], Value::Bool(true), "{reply1}");

    // 3. Restart the local Daemon: fresh 32-byte token and new PID in daemon.json.
    crate::daemon::json_of(COLLIE.as_ref(), &env, &["daemon", "restart", "--json"]);
    let rt2 = files.running().unwrap().expect("daemon 2 running");
    assert_ne!(rt2.pid, rt1.pid);
    assert_ne!(rt2.token.expose(), rt1.token.expose());

    // 4. WITHOUT restarting `goodfetch-collie mcp`, the next stdio call rediscovers daemon.json and succeeds.
    write_json_line(
        &mut stdin_d,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "run_start", "arguments": {} }
        }),
    );
    let reply2 = stdout_d.try_next().unwrap().expect("run_start 2");
    assert_eq!(reply2["id"], 3);
    assert_ne!(reply2["result"]["isError"], Value::Bool(true), "{reply2}");

    // 5. Stop the local Daemon completely: `--daemon` automatically starts Daemon 3 on the next call.
    crate::daemon::json_of(COLLIE.as_ref(), &env, &["daemon", "stop", "--json"]);
    assert!(files.running().unwrap().is_none());
    write_json_line(
        &mut stdin_d,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "run_start", "arguments": {} }
        }),
    );
    let reply3 = stdout_d.try_next().unwrap().expect("run_start 3");
    assert_eq!(reply3["id"], 4);
    assert_ne!(reply3["result"]["isError"], Value::Bool(true), "{reply3}");
    let rt3 = files
        .running()
        .unwrap()
        .expect("daemon 3 started by --daemon");
    assert_ne!(rt3.pid, rt2.pid);
    assert_ne!(rt3.token.expose(), rt2.token.expose());

    drop(stdin_d);
    let _ = stdout_d.try_next().unwrap();
    let stderr_d = stdout_d.stderr_to_end();
    assert!(
        proc_daemon.child().wait().unwrap().success(),
        "mcp --daemon exited cleanly:\n{stderr_d}"
    );

    // 6. Start `goodfetch-collie mcp` (`Choice::Auto`) while Daemon 3 is running:
    //    stopping the Daemon fails closed with typed `connection_lost` (NEVER falls back to Attached),
    //    and starting Daemon 4 lets the SAME stdio process reconnect seamlessly.
    let (proc_auto, mut stdin_a, mut stdout_a) = spawn_initialized_stdio_mcp(&env, &["mcp"]);
    write_json_line(
        &mut stdin_a,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "run_start", "arguments": {} }
        }),
    );
    let auto1 = stdout_a.try_next().unwrap().expect("auto run_start 1");
    assert_ne!(auto1["result"]["isError"], Value::Bool(true), "{auto1}");

    crate::daemon::json_of(COLLIE.as_ref(), &env, &["daemon", "stop", "--json"]);
    assert!(files.running().unwrap().is_none());
    write_json_line(
        &mut stdin_a,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "run_start", "arguments": {} }
        }),
    );
    let auto_stopped = stdout_a
        .try_next()
        .unwrap()
        .expect("auto stopped connection_lost");
    assert_eq!(auto_stopped["id"], 3);
    assert_eq!(auto_stopped["result"]["isError"], Value::Bool(true));
    assert_eq!(
        auto_stopped["result"]["structuredContent"]["code"],
        "connection_lost"
    );
    assert_eq!(
        auto_stopped["result"]["structuredContent"]["retryable"],
        Value::Bool(true)
    );
    assert!(
        files.running().unwrap().is_none(),
        "Choice::Auto must not start a Daemon or switch to in-process Attached mid-session"
    );

    crate::daemon::json_of(COLLIE.as_ref(), &env, &["daemon", "start", "--json"]);
    write_json_line(
        &mut stdin_a,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "run_start", "arguments": {} }
        }),
    );
    let auto_reconn = stdout_a
        .try_next()
        .unwrap()
        .expect("auto reconnected run_start");
    assert_eq!(auto_reconn["id"], 4);
    assert_ne!(
        auto_reconn["result"]["isError"],
        Value::Bool(true),
        "{auto_reconn}"
    );

    drop(stdin_a);
    let _ = stdout_a.try_next().unwrap();
    let stderr_a = stdout_a.stderr_to_end();
    assert!(
        proc_auto.child().wait().unwrap().success(),
        "mcp auto exited cleanly:\n{stderr_a}"
    );
}

#[test]
fn mcp_http_stateful_and_stateless_reconnect_after_local_daemon_restart_with_fresh_token() {
    use std::io::Read as _;

    use goodfetch_engine::daemon::files::DaemonFiles;
    use goodfetch_engine::home::Home;
    use goodfetch_protocol::connection::ProductVersion;
    use rmcp::model::ProtocolVersion;
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;

    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let env = TestEnv::new();
    let _stop = crate::daemon::StopsTheDaemon::of(&env, COLLIE);
    let home = Home::new(env.home().to_owned());
    let files = DaemonFiles::of(&home, &version);

    crate::daemon::json_of(COLLIE.as_ref(), &env, &["daemon", "start", "--json"]);
    let rt1 = files.running().unwrap().expect("daemon 1 running");

    let mut command = std::process::Command::new(COLLIE);
    command
        .env_clear()
        .envs(env.env_os())
        .args(["mcp", "--http", "127.0.0.1:0", "--daemon"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let process = env.spawn(&mut command).unwrap();
    let mut stdout = BufReader::new(process.child().stdout.take().unwrap());
    let stderr = process.child().stderr.take().unwrap();
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        let mut reader = BufReader::new(stderr);
        let _ = reader.read_to_string(&mut buf);
        buf
    });
    let mut line = String::new();
    assert!(stdout.read_line(&mut line).unwrap() > 0);
    let startup: Value = serde_json::from_str(line.trim()).unwrap();
    let url = startup["address"].as_str().unwrap().to_owned();
    let token = startup["token"].as_str().unwrap().to_owned();

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let http = reqwest_client(&[]);
        let post_stateless = |http: &reqwest::Client, url: &str, token: &str| {
            let http = http.clone();
            let url = url.to_owned();
            let token = token.to_owned();
            async move {
                let resp = http
                    .post(&url)
                    .header("Authorization", format!("Bearer {token}"))
                    .header("Accept", "application/json, text/event-stream")
                    .header(
                        "MCP-Protocol-Version",
                        ProtocolVersion::V_2026_07_28.as_str(),
                    )
                    .header("Mcp-Method", "tools/call")
                    .header("Mcp-Name", "run_start")
                    .json(&json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "tools/call",
                        "params": {
                            "name": "run_start",
                            "arguments": {},
                            "_meta": {
                                "io.modelcontextprotocol/protocolVersion": ProtocolVersion::V_2026_07_28.as_str(),
                                "io.modelcontextprotocol/clientCapabilities": {},
                                "io.modelcontextprotocol/clientInfo": { "name": "http-it-stateless", "version": "1.0.0" }
                            }
                        }
                    }))
                    .send()
                    .await
                    .expect("stateless POST");
                assert_eq!(resp.status(), 200);
                let text = resp.text().await.unwrap();
                serde_json::from_str::<Value>(&text).unwrap_or_else(|_| {
                    text.lines()
                        .find_map(|l| {
                            l.strip_prefix("data:")
                                .and_then(|d| serde_json::from_str::<Value>(d.trim()).ok())
                        })
                        .expect("JSON or SSE response")
                })
            }
        };

        let client = ()
            .serve(StreamableHttpClientTransport::with_client(
                http.clone(),
                StreamableHttpClientTransportConfig::with_uri(url.clone())
                    .auth_header(token.clone()),
            ))
            .await
            .expect("rmcp stateful HTTP initialized");

        let before_stateful = client
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("stateful call 1");
        assert_ne!(before_stateful.is_error, Some(true), "{before_stateful:?}");

        let before_stateless = post_stateless(&http, &url, &token).await;
        assert_ne!(
            before_stateless["result"]["isError"],
            Value::Bool(true),
            "{before_stateless}"
        );

        // Restart the local Daemon (new PID + fresh 32-byte token in daemon.json).
        crate::daemon::json_of(COLLIE.as_ref(), &env, &["daemon", "restart", "--json"]);
        let rt2 = files.running().unwrap().expect("daemon 2 running");
        assert_ne!(rt2.pid, rt1.pid);
        assert_ne!(rt2.token.expose(), rt1.token.expose());

        // WITHOUT restarting `mcp --http` or recreating the stateful session,
        // both stateful and stateless HTTP calls reconnect cleanly!
        let after_stateful = client
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("stateful call 2 after Daemon restart");
        assert_ne!(after_stateful.is_error, Some(true), "{after_stateful:?}");

        let after_stateless = post_stateless(&http, &url, &token).await;
        assert_ne!(
            after_stateless["result"]["isError"],
            Value::Bool(true),
            "{after_stateless}"
        );

        let _ = client.cancel().await;
    });

    #[cfg(unix)]
    process.terminate().expect("signal mcp --http with SIGTERM");
    #[cfg(windows)]
    process
        .interrupt()
        .expect("signal mcp --http with CTRL_BREAK_EVENT");
    let status = process
        .wait_within(Duration::from_secs(15))
        .expect("wait for mcp --http shutdown")
        .expect("mcp --http exited within 15s");
    let stderr_text = stderr_thread.join().unwrap_or_default();
    assert!(
        status.success(),
        "mcp --http exited cleanly: {status}\n{stderr_text}"
    );
}
