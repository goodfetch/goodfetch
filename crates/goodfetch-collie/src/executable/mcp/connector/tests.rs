use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::daemon::files::DaemonFiles;
use goodfetch_engine::home::Home;
use goodfetch_engine::settings::{SettingsError, SettingsFiles};
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Channel, Identity};
use goodfetch_mcp::engine::CallMeta;
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::group::RUN_MOVED;
use goodfetch_protocol::jsonrpc::{ErrorObject, Message, TraceContext};
use rstest::rstest;
use serde_json::{Map, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::runtime::{self, Threads};

fn test_daemon_context(home: &Home, timeout: ConnectTimeout) -> McpDaemonContext {
    let version = ProductVersion::parse("0.1.0").unwrap();
    let identity = Identity {
        product: Product::Collie,
        product_version: version.clone(),
        channel: Channel::CratesIo,
    };
    let settings = SettingsFiles::of(home, &version).machine_settings(Product::Collie);
    let env = BTreeMap::new();
    let machine = Machine::new(
        &identity,
        home,
        &env,
        Some(PathBuf::from("/usr/local/bin/goodfetch-collie")),
        Clock::system(),
        &settings,
    );
    McpDaemonContext::from_machine(&machine, timeout)
}

async fn send_json_reply(write: &mut (impl tokio::io::AsyncWrite + Unpin), payload: &Value) {
    let mut bytes = serde_json::to_vec(payload).unwrap();
    bytes.push(b'\n');
    write.write_all(&bytes).await.unwrap();
    write.flush().await.unwrap();
}

fn handover_refusal_json(id: &goodfetch_protocol::jsonrpc::RequestId, msg: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32000,
            "message": msg,
            "data": {
                "code": "protocol_version_unsupported",
                "retryable": false,
                "handover": true,
                "fix": "Wait for replacement."
            }
        }
    })
}

fn hello_ok_json(id: &goodfetch_protocol::jsonrpc::RequestId, instance: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocol_version": "0.1",
            "product": "collie",
            "product_version": "0.1.0",
            "engine_instance": instance,
            "timeouts": []
        }
    })
}

#[test]
fn redirect_ca_file_prefers_tls_target_and_falls_back_to_ssl_cert_file() {
    let mut env = BTreeMap::new();
    env.insert(
        OsString::from("SSL_CERT_FILE"),
        OsString::from("/etc/ssl/env-ca.pem"),
    );

    let tls_with_ca = DaemonTarget::Tls {
        host: "localhost".to_owned(),
        port: 7878,
        label: "wss://localhost:7878".to_owned(),
        ca_file: Some(PathBuf::from("/etc/ssl/target-ca.pem")),
        loopback_localhost_fallback: false,
    };
    assert_eq!(
        redirect_ca_file(&tls_with_ca, &env),
        Some(PathBuf::from("/etc/ssl/target-ca.pem"))
    );

    let plain = DaemonTarget::Plain(DaemonEndpoint::Tcp(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        7878,
    )));
    assert_eq!(
        redirect_ca_file(&plain, &env),
        Some(PathBuf::from("/etc/ssl/env-ca.pem"))
    );

    let empty_env = BTreeMap::new();
    assert_eq!(redirect_ca_file(&plain, &empty_env), None);

    let cfg = daemon_link_config(
        Product::Collie,
        ProductVersion::parse("0.1.0").unwrap(),
        &DaemonToken::new("tok"),
        &tls_with_ca,
        &env,
        Some(Duration::from_millis(450)),
    );
    assert!(cfg.redirect_dialer.is_some());
    assert_eq!(cfg.connect_timeout, Some(Duration::from_millis(450)));
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "unit test writes a temporary goodfetch.toml before any async worker runs"
)]
fn resolve_connect_timeout_reads_project_file_and_falls_back_to_default() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        resolve_connect_timeout(Ok(dir.path().to_path_buf()))
            .unwrap()
            .remaining(),
        Some(Duration::from_secs(30))
    );

    std::fs::write(
        dir.path().join("goodfetch.toml"),
        "version = \"0.1\"\n\n[settings.timeout]\nconnect = 350\n",
    )
    .unwrap();
    let nested_dir = dir.path().join("sub").join("nested");
    std::fs::create_dir_all(&nested_dir).unwrap();

    assert_eq!(
        resolve_connect_timeout(Ok(nested_dir)).unwrap().remaining(),
        Some(Duration::from_millis(350))
    );
}

#[test]
fn resolve_connect_timeout_rejects_unreadable_cwd() {
    let err = resolve_connect_timeout(Err(io::Error::new(io::ErrorKind::NotFound, "missing cwd")))
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::SETTING_INVALID);
}

#[rstest]
#[case::malformed_toml("not = [valid toml", ErrorCode::SETTING_INVALID)]
#[case::unsupported_format_version(
    "version = \"99.0\"\n\n[settings.timeout]\nconnect = 500\n",
    ErrorCode::FORMAT_VERSION_UNSUPPORTED
)]
#[case::zero_connect_timeout(
    "version = \"0.1\"\n\n[settings.timeout]\nconnect = 0\n",
    ErrorCode::SETTING_INVALID
)]
#[case::non_integer_connect_timeout(
    "version = \"0.1\"\n\n[settings.timeout]\nconnect = \"fast\"\n",
    ErrorCode::SETTING_INVALID
)]
fn resolve_connect_timeout_rejects_invalid_project_files(
    #[case] contents: &str,
    #[case] expected: ErrorCode,
) {
    let dir = tempfile::tempdir().unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test writes invalid temporary goodfetch.toml files before any async worker runs"
    )]
    std::fs::write(dir.path().join("goodfetch.toml"), contents).unwrap();
    let err = resolve_connect_timeout(Ok(dir.path().to_path_buf())).unwrap_err();
    assert_eq!(err.code(), expected, "contents={contents:?} err={err:?}");
}

#[test]
#[expect(
    clippy::disallowed_types,
    reason = "unit test uses a loopback TCP listener to exercise service-socket ADR 0098 handover"
)]
fn service_socket_handover_keeps_retrying_service_socket_without_overwriting_flag() {
    let rt = runtime::multi_thread(Threads::of(None));
    rt.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path().to_owned());
        let version = ProductVersion::parse("0.1.0").unwrap();
        let files = DaemonFiles::of(&home, &version);
        let _serving_lock = files.serving_lock().unwrap();

        // Publish a still-stopping Daemon's runtime file pointing to a dead port.
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead.local_addr().unwrap();
        drop(dead);
        files
            .publish(&DaemonRuntimeFile {
                version: version.clone(),
                pid: 99_999,
                endpoint: DaemonEndpoint::Tcp(dead_addr),
                token: DaemonToken::new("stale-stopping-tok"),
            })
            .unwrap();

        // Service socket hands over on attempt 1, then activates the pick on attempt 2.
        let service_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service_addr = service_listener.local_addr().unwrap();
        let tasks = TaskTracker::new();
        tasks.spawn(async move {
            let (s1, _) = service_listener.accept().await.unwrap();
            let (r1, mut w1) = s1.into_split();
            let line1 = BufReader::new(r1)
                .lines()
                .next_line()
                .await
                .unwrap()
                .unwrap();
            let Message::Request(h1) = serde_json::from_str(&line1).unwrap() else {
                panic!("expected first service hello");
            };
            send_json_reply(
                &mut w1,
                &handover_refusal_json(&h1.id, "service Daemon handing over"),
            )
            .await;
            drop(w1);

            let (s2, _) = service_listener.accept().await.unwrap();
            let (r2, mut w2) = s2.into_split();
            let mut lines2 = BufReader::new(r2).lines();
            let second_line = lines2.next_line().await.unwrap().unwrap();
            let Message::Request(h2) = serde_json::from_str(&second_line).unwrap() else {
                panic!("expected second service hello");
            };
            assert_eq!(h2.params.unwrap()["token"], "service-persistent-tok");
            send_json_reply(&mut w2, &hello_ok_json(&h2.id, "service-replacement-pick")).await;
            let _ = lines2.next_line().await;
        });

        let ctx = test_daemon_context(&home, ConnectTimeout::after(Duration::from_secs(3)));
        let initial = DiscoveredMcpDaemon {
            target: DaemonTarget::Plain(DaemonEndpoint::Tcp(service_addr)),
            token: DaemonToken::new("service-persistent-tok"),
            remote: false,
            service: true,
            pid: None,
        };
        let (link, resolved) = open_verified_daemon_link(initial, &ctx, &Handle::current())
            .await
            .unwrap_or_else(|err| {
                panic!(
                    "service handover must retry service socket instead of dead runtime file: {:?}",
                    err.into_engine_link_error()
                )
            });
        assert!(resolved.service);
        link.close().await;
        ctx.shutdown_tasks().await;
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn auto_unreachable_fails_closed_for_active_local_daemon_and_service_and_falls_back_when_stopped() {
    let rt = runtime::multi_thread(Threads::of(None));
    rt.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path().to_owned());
        let version = ProductVersion::parse("0.1.0").unwrap();
        let files = DaemonFiles::of(&home, &version);
        let ctx = test_daemon_context(&home, ConnectTimeout::after(Duration::from_secs(3)));
        let target = DaemonTarget::Plain(DaemonEndpoint::Tcp(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            7878,
        )));

        // 1. Broken service socket always fails closed under Auto.
        let service_err = handle_mcp_daemon_open_error(
            Choice::Auto,
            McpDaemonOpenError::Unreachable {
                target: target.clone(),
                remote: false,
                service: true,
                message: "service down".to_owned(),
            },
            &ctx,
            &Handle::current(),
        )
        .await
        .expect_err("unreachable service must fail closed under Auto");
        assert_eq!(service_err.into_error().data.code, "daemon_unreachable");

        // 2. Active local Daemon holding serving_lock fails closed under Auto.
        let serving_lock = files.serving_lock().unwrap();
        files
            .publish(&DaemonRuntimeFile {
                version: version.clone(),
                pid: 42_424,
                endpoint: DaemonEndpoint::Tcp(SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    7878,
                )),
                token: DaemonToken::new("active-tok"),
            })
            .unwrap();
        let active_err = handle_mcp_daemon_open_error(
            Choice::Auto,
            McpDaemonOpenError::Unreachable {
                target: target.clone(),
                remote: false,
                service: false,
                message: "dropped hello".to_owned(),
            },
            &ctx,
            &Handle::current(),
        )
        .await
        .expect_err("unreachable active local Daemon must fail closed under Auto");
        assert_eq!(active_err.into_error().data.code, "daemon_unreachable");

        // 3. Once the local Daemon stops and releases serving_lock, Auto falls back.
        drop(serving_lock);
        handle_mcp_daemon_open_error(
            Choice::Auto,
            McpDaemonOpenError::Unreachable {
                target,
                remote: false,
                service: false,
                message: "stopped in race".to_owned(),
            },
            &ctx,
            &Handle::current(),
        )
        .await
        .unwrap_or_else(|err| {
            panic!(
                "stopped local Daemon allows Auto fallback: {:?}",
                err.into_error()
            )
        });
        ctx.shutdown_tasks().await;
    });
}

#[test]
#[expect(
    clippy::disallowed_types,
    reason = "unit test uses a loopback TCP listener to exercise DaemonConnector ADR 0098 handover"
)]
fn daemon_connector_follows_local_adr_0098_handover_within_connect_timeout() {
    let rt = runtime::multi_thread(Threads::of(None));
    rt.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path().to_owned());
        let version = ProductVersion::parse("0.1.0").unwrap();

        let old_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let old_addr = old_listener.local_addr().unwrap();
        let new_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let new_addr = new_listener.local_addr().unwrap();

        let tasks = TaskTracker::new();
        let files = DaemonFiles::of(&home, &version);
        let _old_lock = files.serving_lock().unwrap();
        let old_pid = 11_111_u32;
        let new_pid = 22_222_u32;
        let old_file = DaemonRuntimeFile {
            version: version.clone(),
            pid: old_pid,
            endpoint: DaemonEndpoint::Tcp(old_addr),
            token: DaemonToken::new("old-tok"),
        };
        files.publish(&old_file).unwrap();

        // Old Daemon refuses hello with handover: true, then publishes replacement pick.
        let home_for_task = home.clone();
        let version_for_task = version.clone();
        tasks.spawn(async move {
            let (stream, _) = old_listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let line = lines.next_line().await.unwrap().unwrap();
            let Message::Request(hello) = serde_json::from_str(&line).unwrap() else {
                panic!("expected hello");
            };
            send_json_reply(
                &mut write,
                &handover_refusal_json(&hello.id, "refused for handover"),
            )
            .await;
            drop(write);

            // Publish replacement pick runtime file.
            let replacement = DaemonRuntimeFile {
                version: version_for_task.clone(),
                pid: new_pid,
                endpoint: DaemonEndpoint::Tcp(new_addr),
                token: DaemonToken::new("new-tok"),
            };
            DaemonFiles::of(&home_for_task, &version_for_task)
                .publish(&replacement)
                .unwrap();

            let (stream2, _) = new_listener.accept().await.unwrap();
            let (read2, mut write2) = stream2.into_split();
            let mut lines2 = BufReader::new(read2).lines();
            let second_line = lines2.next_line().await.unwrap().unwrap();
            let Message::Request(hello2) = serde_json::from_str(&second_line).unwrap() else {
                panic!("expected replacement hello");
            };
            assert_eq!(hello2.params.unwrap()["token"], "new-tok");
            send_json_reply(&mut write2, &hello_ok_json(&hello2.id, "replacement-pick")).await;
            let _ = lines2.next_line().await;
        });

        let ctx = test_daemon_context(&home, ConnectTimeout::after(Duration::from_secs(3)));
        let (connector, cleanup) = DaemonConnector::new(
            DiscoveredMcpDaemon::from_runtime_file(old_file),
            Choice::Auto,
            ctx,
            Handle::current(),
            None,
        );
        let link = connector
            .connect()
            .await
            .expect("DaemonConnector must follow handover to replacement pick");
        link.close().await;
        cleanup.shutdown().await;
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn in_memory_connector_disables_redirects_and_surfaces_run_moved_unchanged() {
    let rt = runtime::multi_thread(Threads::of(None));
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let (network, dialer) = transport::in_memory();
        let (mut listener, _) = Network::InMemory(network)
            .listen_at(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();

        tasks.spawn(async move {
            let conn = listener.accept().await.unwrap();
            let (read, mut write) = conn.split();
            let mut lines = BufReader::new(read).lines();

            // Answer hello.
            let hello_line = lines.next_line().await.unwrap().unwrap();
            let Message::Request(hello) = serde_json::from_str(&hello_line).unwrap() else {
                panic!("expected hello request");
            };
            let mut reply = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": hello.id,
                "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": "0.1.0",
                    "engine_instance": "in-memory-test",
                    "timeouts": []
                }
            }))
            .unwrap();
            reply.push(b'\n');
            write.write_all(&reply).await.unwrap();
            write.flush().await.unwrap();

            // Answer the tool call with run_moved carrying a valid advertise_url.
            let call_line = lines.next_line().await.unwrap().unwrap();
            let Message::Request(call) = serde_json::from_str(&call_line).unwrap() else {
                panic!("expected tool call");
            };
            let mut details = Map::new();
            details.insert("run_id".to_owned(), json!("run-1"));
            details.insert("advertise_url".to_owned(), json!("ws://127.0.0.1:9"));
            let err = ErrorObject::from_definition(
                &RUN_MOVED,
                "Run moved to another member.".to_owned(),
                details,
            );
            let mut err_reply = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": call.id,
                "error": err,
            }))
            .unwrap();
            err_reply.push(b'\n');
            write.write_all(&err_reply).await.unwrap();
            write.flush().await.unwrap();
        });

        let config = in_memory_link_config(
            Product::Collie,
            ProductVersion::parse("0.1.0").unwrap(),
            None,
        );
        assert!(config.redirect_dialer.is_none());
        assert!(config.connect_timeout.is_none());

        let connector = InMemoryConnector { dialer, config };
        let link = connector.connect().await.expect("in-memory connect ok");
        let err = link
            .call(
                "run.report",
                Map::new(),
                TraceContext::default(),
                None,
                CallMeta::default(),
                CancellationToken::new(),
            )
            .await
            .expect_err("InMemoryConnector must surface run_moved unchanged");
        assert_eq!(err.data.code, "run_moved");

        link.close().await;
        tasks.close();
        tasks.wait().await;
    });
}

#[expect(
    clippy::disallowed_types,
    reason = "unit test helper binds a loopback TCP listener acting as one scripted Daemon generation"
)]
async fn spawn_one_shot_hello_daemon(
    tasks: &TaskTracker,
    expected_token: &'static str,
    instance: &'static str,
) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tasks.spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let hello_line = lines.next_line().await.unwrap().unwrap();
        let Message::Request(hello) = serde_json::from_str(&hello_line).unwrap() else {
            panic!("expected hello");
        };
        assert_eq!(hello.params.unwrap()["token"], expected_token);
        send_json_reply(&mut write, &hello_ok_json(&hello.id, instance)).await;
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(Message::Request(req)) = serde_json::from_str(&line) {
                send_json_reply(
                    &mut write,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": req.id,
                        "result": { "instance": instance }
                    }),
                )
                .await;
            }
        }
    });
    addr
}

#[test]
fn local_daemon_connector_rediscovers_daemon_json_fresh_token_and_port_on_reconnect() {
    let rt = runtime::multi_thread(Threads::of(None));
    rt.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path().to_owned());
        let version = ProductVersion::parse("0.1.0").unwrap();
        let files = DaemonFiles::of(&home, &version);
        let tasks = TaskTracker::new();

        // Generation 1 local Daemon with 32-byte hex token and port 1.
        let token1 = "1111111111111111111111111111111111111111111111111111111111111111";
        let addr1 = spawn_one_shot_hello_daemon(&tasks, token1, "local-gen-1").await;
        let lock1 = files.serving_lock().unwrap();
        let gen1_runtime = DaemonRuntimeFile {
            version: version.clone(),
            pid: 31_001,
            endpoint: DaemonEndpoint::Tcp(addr1),
            token: DaemonToken::new(token1),
        };
        files.publish(&gen1_runtime).unwrap();

        let ctx = test_daemon_context(&home, ConnectTimeout::after(Duration::from_secs(3)));
        let (initial_link, resolved1) = open_verified_daemon_link(
            DiscoveredMcpDaemon::from_runtime_file(gen1_runtime),
            &ctx,
            &Handle::current(),
        )
        .await
        .unwrap_or_else(|err| panic!("initial open failed: {:?}", err.into_engine_link_error()));

        let (connector, cleanup) = DaemonConnector::new(
            resolved1,
            Choice::Auto,
            ctx,
            Handle::current(),
            Some(initial_link),
        );

        // First connect() reuses the already-open initial link.
        let link1 = connector.connect().await.expect("reuse initial link");
        let r1 = link1
            .call(
                "run.report",
                Map::new(),
                TraceContext::default(),
                None,
                CallMeta::default(),
                CancellationToken::new(),
            )
            .await
            .expect("call on gen 1");
        assert_eq!(r1["instance"], "local-gen-1");
        link1.close().await;
        drop(lock1);

        // Simulate local Daemon restart: new serving lock, brand-new 32-byte token & new port.
        let token2 = "2222222222222222222222222222222222222222222222222222222222222222";
        let addr2 = spawn_one_shot_hello_daemon(&tasks, token2, "local-gen-2").await;
        let _lock2 = files.serving_lock().unwrap();
        files
            .publish(&DaemonRuntimeFile {
                version: version.clone(),
                pid: 31_002,
                endpoint: DaemonEndpoint::Tcp(addr2),
                token: DaemonToken::new(token2),
            })
            .unwrap();

        // Reconnect MUST re-read daemon.json to pick up token2 and addr2.
        let link2 = connector
            .connect()
            .await
            .expect("rediscover restarted local Daemon");
        let r2 = link2
            .call(
                "run.report",
                Map::new(),
                TraceContext::default(),
                None,
                CallMeta::default(),
                CancellationToken::new(),
            )
            .await
            .expect("call on gen 2");
        assert_eq!(r2["instance"], "local-gen-2");

        link2.close().await;
        cleanup.shutdown().await;
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn choice_auto_fails_closed_when_local_daemon_stopped_and_choice_daemon_attempts_start() {
    let rt = runtime::multi_thread(Threads::of(None));
    rt.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path().to_owned());
        let version = ProductVersion::parse("0.1.0").unwrap();
        let files = DaemonFiles::of(&home, &version);
        let tasks = TaskTracker::new();

        let stale_discovered = DiscoveredMcpDaemon {
            target: DaemonTarget::Plain(DaemonEndpoint::Tcp(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                9,
            ))),
            token: DaemonToken::new("stale-tok"),
            remote: false,
            service: false,
            pid: Some(40_001),
        };

        // 1. Choice::Auto when no local Daemon is running -> fails closed with Transport
        //    (NEVER silently switches to an in-process Attached engine).
        let ctx_auto = test_daemon_context(&home, ConnectTimeout::after(Duration::from_secs(3)));
        let (auto_connector, auto_cleanup) = DaemonConnector::new(
            stale_discovered.clone(),
            Choice::Auto,
            ctx_auto,
            Handle::current(),
            None,
        );
        let stopped_err = auto_connector
            .connect()
            .await
            .expect_err("Auto connector must fail closed when local Daemon is stopped");
        assert!(
            matches!(stopped_err, EngineLinkError::Transport(ref msg) if msg.contains("not running")),
            "unexpected Auto stopped error: {stopped_err:?}"
        );

        // 2. Choice::Daemon when no local Daemon is running invokes `daemon_for_mcp(true)`
        //    (which checks machine settings before starting); an unreadable settings error
        //    surfaces as EngineLinkError::Refused proving the start path ran.
        let mut ctx_daemon =
            test_daemon_context(&home, ConnectTimeout::after(Duration::from_secs(3)));
        ctx_daemon.machine.settings = Err(SettingsError::Invalid {
            key: "daemon.idle_timeout".to_owned(),
            layer: None,
            reason: "forced invalid machine setting for start-path check".to_owned(),
        });
        let (daemon_connector, daemon_cleanup) = DaemonConnector::new(
            stale_discovered,
            Choice::Daemon,
            ctx_daemon,
            Handle::current(),
            None,
        );
        let start_err = daemon_connector
            .connect()
            .await
            .expect_err("Daemon connector must attempt start path and surface Refused");
        assert!(
            matches!(start_err, EngineLinkError::Refused(ref obj) if obj.data.code == "setting_invalid"),
            "expected setting_invalid Refused from start path, got: {start_err:?}"
        );

        // 3. Once a local Daemon starts and publishes daemon.json, Choice::Auto reconnects.
        let live_token = "3333333333333333333333333333333333333333333333333333333333333333";
        let live_addr = spawn_one_shot_hello_daemon(&tasks, live_token, "local-restarted").await;
        let _serving_lock = files.serving_lock().unwrap();
        files
            .publish(&DaemonRuntimeFile {
                version,
                pid: 40_002,
                endpoint: DaemonEndpoint::Tcp(live_addr),
                token: DaemonToken::new(live_token),
            })
            .unwrap();

        let link = auto_connector
            .connect()
            .await
            .expect("Auto connector reconnects once local Daemon is running again");
        let reply = link
            .call(
                "run.report",
                Map::new(),
                TraceContext::default(),
                None,
                CallMeta::default(),
                CancellationToken::new(),
            )
            .await
            .expect("call succeeds after local Daemon returns");
        assert_eq!(reply["instance"], "local-restarted");

        link.close().await;
        auto_cleanup.shutdown().await;
        daemon_cleanup.shutdown().await;
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn remote_daemon_connector_retains_configured_url_and_token_ignoring_local_daemon_json() {
    let rt = runtime::multi_thread(Threads::of(None));
    rt.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path().to_owned());
        let version = ProductVersion::parse("0.1.0").unwrap();
        let files = DaemonFiles::of(&home, &version);
        let tasks = TaskTracker::new();

        // Publish an unrelated local daemon.json pointing to a dead port with a different token.
        let _local_lock = files.serving_lock().unwrap();
        files
            .publish(&DaemonRuntimeFile {
                version,
                pid: 55_555,
                endpoint: DaemonEndpoint::Tcp(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9)),
                token: DaemonToken::new("local-should-be-ignored"),
            })
            .unwrap();

        let remote_addr =
            spawn_one_shot_hello_daemon(&tasks, "remote-configured-tok", "remote-daemon").await;
        let remote = DiscoveredMcpDaemon {
            target: DaemonTarget::Plain(DaemonEndpoint::Tcp(remote_addr)),
            token: DaemonToken::new("remote-configured-tok"),
            remote: true,
            service: false,
            pid: None,
        };
        let ctx = test_daemon_context(&home, ConnectTimeout::after(Duration::from_secs(3)));
        let (connector, cleanup) =
            DaemonConnector::new(remote, Choice::Auto, ctx, Handle::current(), None);

        let link = connector
            .connect()
            .await
            .expect("remote connector must use configured target and token");
        let reply = link
            .call(
                "run.report",
                Map::new(),
                TraceContext::default(),
                None,
                CallMeta::default(),
                CancellationToken::new(),
            )
            .await
            .expect("remote call ok");
        assert_eq!(reply["instance"], "remote-daemon");

        link.close().await;
        cleanup.shutdown().await;
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn in_memory_connector_fails_closed_when_attached_engine_stops_without_restarting() {
    let rt = runtime::multi_thread(Threads::of(None));
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let (listener, _) = Network::InMemory(network)
            .listen_at(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        // Simulate the in-process Attached engine exiting (dropping its listener).
        drop(listener);

        let connector = InMemoryConnector {
            dialer,
            config: in_memory_link_config(
                Product::Collie,
                ProductVersion::parse("0.1.0").unwrap(),
                None,
            ),
        };
        let err = connector
            .connect()
            .await
            .expect_err("dead in-process Attached engine must never restart in place (ADR 0148)");
        assert!(
            matches!(err, EngineLinkError::Transport(ref msg) if msg.contains("in-process engine")),
            "unexpected InMemoryConnector error: {err:?}"
        );
    });
}
