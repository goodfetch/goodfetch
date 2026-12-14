//! Daemon group shared Secret provider enforcement end to end (ADR 0055,
//! #672): in a Daemon group, `run_state.key_reference` and rotating
//! credentials (`secrets.resolve_each_use`) refuse `keychain:` and
//! `secretfile:` with `secret_provider_not_shared` naming a shared Secret
//! provider as the fix; a shared provider (the loopback Vault KV v2
//! stand-in) works, and a Run sealed on one Group member and moved by
//! Checkpoint to another opens there; on a single machine,
//! `run_state.key_reference` still defaults to the encrypted local file or
//! OS keychain.

#![expect(
    clippy::disallowed_types,
    reason = "the Vault stand-in server, outside the engine, counts requests with standard atomics (ADR 0062)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "the Vault stand-in server and test harness run on the test runtime and copy the Checkpoint folder between member homes (ADR 0062)"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::run_key::Sealed;
use goodfetch_engine::run_state::{RunStateOptions, SecretColumn};
use goodfetch_engine::runs::RunKeyError;
use goodfetch_engine::secrets::{Keychain, Purpose, secret_error};
use goodfetch_engine::settings::SettingsFiles;
use goodfetch_engine::sync::Mutex;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, Connection, Network};
use goodfetch_engine::{
    CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine, Handler,
    Identity,
};
use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::secrets::SECRET_PROVIDER_NOT_SHARED;
use goodfetch_test_support::TestEnv;
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

/// The token the loopback Vault stand-in accepts; visibly fake.
const VAULT_TOKEN: &str = "stand-in-group-vault-token";

/// A fixed 32-byte key-encryption key (Base64) served by the Vault stand-in.
const VAULT_KEK: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

const SEAL: Operation = Operation {
    name: "test.seal",
    description: "Seals a plaintext value under the Run's data key and returns Base64 ciphertext.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
};

const OPEN: Operation = Operation {
    name: "test.open",
    description: "Opens Base64 ciphertext under the Run's data key.",
    ..SEAL
};

const RESOLVE_ROTATING: Operation = Operation {
    name: "test.resolve_rotating",
    description: "Resolves a rotating Secret reference through the Run's Secrets driver.",
    ..SEAL
};

const SECRET_COL: SecretColumn = SecretColumn {
    table: "test_secrets",
    column: "value",
};

fn key_error(error: &RunKeyError) -> CallError {
    match error {
        RunKeyError::Secret(secret) => secret_error(secret),
        other => CallError::protocol(ProtocolFailure::InternalError, other.to_string()),
    }
}

fn test_contribution(
    sealed_slot: Arc<Mutex<Option<Sealed>>>,
    observed_rotating: Arc<Mutex<Vec<String>>>,
) -> Contribution {
    let seal_slot = Arc::clone(&sealed_slot);
    let open_slot = sealed_slot;
    Contribution::new("test-group-secrets")
        .with_handler(Handler::new(
            &SEAL,
            move |params: Value, context: CallContext| {
                let seal_slot = Arc::clone(&seal_slot);
                async move {
                    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                    let run = context.runs().live(run_id).await.map_err(|error| {
                        CallError::protocol(ProtocolFailure::InternalError, error.to_string())
                    })?;
                    let sealed = run
                        .keys
                        .seal(
                            &SECRET_COL,
                            "1",
                            params["value"].as_str().unwrap().as_bytes(),
                        )
                        .await
                        .map_err(|error| key_error(&error))?;
                    *seal_slot.lock() = Some(sealed);
                    Ok::<Value, CallError>(json!({ "sealed": true }))
                }
            },
        ))
        .with_handler(Handler::new(
            &OPEN,
            move |params: Value, context: CallContext| {
                let open_slot = Arc::clone(&open_slot);
                async move {
                    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                    let run = context.runs().live(run_id).await.map_err(|error| {
                        CallError::protocol(ProtocolFailure::InternalError, error.to_string())
                    })?;
                    let sealed = open_slot
                        .lock()
                        .clone()
                        .expect("test.seal must run before test.open");
                    let opened = run
                        .keys
                        .open(&SECRET_COL, "1", &sealed)
                        .await
                        .map_err(|error| key_error(&error))?;
                    Ok::<Value, CallError>(json!({
                        "value": String::from_utf8(opened.to_vec()).unwrap(),
                    }))
                }
            },
        ))
        .with_handler(Handler::new(
            &RESOLVE_ROTATING,
            move |params: Value, context: CallContext| {
                let observed_rotating = Arc::clone(&observed_rotating);
                async move {
                    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                    let run = context.runs().live(run_id.clone()).await.map_err(|error| {
                        CallError::protocol(ProtocolFailure::InternalError, error.to_string())
                    })?;
                    let reference =
                        SecretReference::parse(params["reference"].as_str().unwrap()).unwrap();
                    let value = run
                        .keys
                        .secrets()
                        .resolve(
                            &reference,
                            &Purpose {
                                placeholder: "oauth_refresh",
                                domain: Some("auth.example"),
                                domains: &["auth.example".to_owned()],
                                layer: None,
                                run_id: Some(&run_id),
                            },
                        )
                        .await
                        .map_err(|error| secret_error(&error))?;
                    observed_rotating
                        .lock()
                        .push(value.expose_secret().to_owned());
                    Ok::<Value, CallError>(json!({ "resolved": true }))
                }
            },
        ))
}

/// Starts a loopback HTTP Vault KV v2 stand-in serving `secret/group` with a
/// static `kek` and an incrementing `rotating` value on each GET.
fn start_vault_stand_in(runtime: &tokio::runtime::Runtime) -> u16 {
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind(SocketAddr::new(
            Ipv4Addr::LOCALHOST.into(),
            0,
        )))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let version = Arc::new(AtomicUsize::new(0));
    runtime.spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let version = Arc::clone(&version);
            let service =
                hyper::service::service_fn(move |request: Request<hyper::body::Incoming>| {
                    let token = request
                        .headers()
                        .get("x-vault-token")
                        .and_then(|value| value.to_str().ok());
                    let (status, body) = if token != Some(VAULT_TOKEN) {
                        (
                            StatusCode::FORBIDDEN,
                            json!({ "errors": ["permission denied"] }).to_string(),
                        )
                    } else if request.uri().path() == "/v1/secret/data/group" {
                        let next = version.fetch_add(1, Ordering::SeqCst) + 1;
                        (
                            StatusCode::OK,
                            json!({
                                "data": {
                                    "data": {
                                        "kek": VAULT_KEK,
                                        "rotating": format!("rotated-token-v{next}"),
                                    },
                                    "metadata": { "version": next }
                                }
                            })
                            .to_string(),
                        )
                    } else {
                        (StatusCode::NOT_FOUND, json!({ "errors": [] }).to_string())
                    };
                    let mut response = Response::new(Full::new(Bytes::from(body)));
                    *response.status_mut() = status;
                    async move { Ok::<_, std::convert::Infallible>(response) }
                });
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tcp), service)
                    .await;
            });
        }
    });
    port
}

struct Client {
    reader: tokio::io::Lines<BufReader<transport::ConnectionReader>>,
    writer: transport::ConnectionWriter,
    next_id: i64,
}

impl Client {
    fn new(connection: Connection) -> Self {
        let (reader, writer) = connection.split();
        Self {
            reader: BufReader::new(reader).lines(),
            writer,
            next_id: 1,
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();
        self.writer.write_all(line.as_bytes()).await.unwrap();
        self.writer.write_all(b"\n").await.unwrap();
        self.writer.flush().await.unwrap();
        loop {
            let reply = self
                .reader
                .next_line()
                .await
                .unwrap()
                .expect("engine answered the call");
            let parsed: Value = serde_json::from_str(&reply).unwrap();
            if parsed.get("id") == Some(&json!(id)) {
                return parsed;
            }
        }
    }

    async fn hello(&mut self) {
        let answer = self
            .call(
                "hello",
                json!({
                    "protocol_version": goodfetch_protocol::catalog::PROTOCOL_VERSION,
                    "needs": "collie",
                    "product_version": "0.1.0",
                    "surface": "cli",
                }),
            )
            .await;
        assert!(answer.get("result").is_some(), "hello failed: {answer}");
    }
}

fn build_engine(
    sealed_slot: Arc<Mutex<Option<Sealed>>>,
    observed_rotating: Arc<Mutex<Vec<String>>>,
) -> Engine {
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_engine::group::contribution())
        .with(goodfetch_secret_providers::contribution())
        .with(test_contribution(sealed_slot, observed_rotating));
    Engine::new(
        Identity {
            product: Product::Collie,
            product_version: ProductVersion::parse("0.1.0").unwrap(),
            channel: Channel::Installer,
        },
        &composition,
    )
    .unwrap()
}

fn dependencies_for(env: &TestEnv, vault_token: Option<&str>) -> Dependencies {
    let mut environment = BTreeMap::new();
    if let Some(token) = vault_token {
        environment.insert(OsString::from("VAULT_TOKEN"), OsString::from(token));
    }
    Dependencies {
        home: Home::new(env.home().to_path_buf()),
        clock: Clock::system(),
        entropy: Entropy::seeded(env.seed()),
        blocking: BlockingPolicy::Threads,
        run_state: RunStateOptions::default(),
        run_state_location: RunStateLocation::PerMajor,
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        environment,
        keychain: Keychain::absent(),
    }
}

fn allow_per_daemon_politeness(env: &TestEnv) {
    let home = Home::new(env.home().to_path_buf());
    let version = ProductVersion::parse("0.1.0").unwrap();
    let files = SettingsFiles::of(&home, &version);
    std::fs::create_dir_all(files.operator_policy().parent().unwrap()).unwrap();
    std::fs::write(
        files.operator_policy(),
        "version = \"0.1\"\n\n[settings.politeness]\nsharing = \"per_daemon\"\n",
    )
    .unwrap();
}

async fn form_two_member_group(lead: &mut Client, member: &mut Client) {
    let formed = lead
        .call(
            "group.init",
            json!({ "name": "lead", "peer_address": "127.0.0.1:0" }),
        )
        .await;
    assert!(formed.get("result").is_some(), "group.init: {formed}");
    let peer_address = formed["result"]["peer_address"]
        .as_str()
        .unwrap()
        .to_owned();
    let authority_key = formed["result"]["authority_key"]
        .as_str()
        .unwrap()
        .to_owned();
    let token = lead.call("group.token", json!({})).await["result"]["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let joined = member
        .call(
            "group.join",
            json!({
                "lead": peer_address,
                "token": token,
                "authority_key": authority_key,
                "name": "member-b",
                "peer_address": "127.0.0.1:0",
            }),
        )
        .await;
    assert!(joined.get("result").is_some(), "group.join: {joined}");
}

async fn assert_local_only_refusals(lead: &mut Client, lead_env: &TestEnv) {
    // 1. Local-only `run_state.key_reference` (`keychain:` and `secretfile:`) refused.
    for (raw, expected_provider) in [
        ("keychain:goodfetch/run-state-key", "keychain"),
        ("secretfile:run-state-key", "secretfile"),
    ] {
        let project_path = lead_env
            .home()
            .join(format!("proj-{expected_provider}.toml"));
        let refused = lead
            .call(
                "run.start",
                json!({
                    "run_id": format!("refused-kek-{expected_provider}"),
                    "project": {
                        "path": project_path.display().to_string(),
                        "settings": { "run_state": { "key_reference": raw } },
                    }
                }),
            )
            .await;
        assert_eq!(
            refused["error"]["data"]["code"],
            json!(SECRET_PROVIDER_NOT_SHARED.name),
            "expected secret_provider_not_shared for {raw}, got {refused}"
        );
        assert_eq!(
            refused["error"]["data"]["provider"],
            json!(expected_provider)
        );
        assert!(
            refused["error"]["data"]["fix"]
                .as_str()
                .unwrap()
                .contains("shared Secret provider"),
            "fix must name a shared Secret provider: {refused}"
        );
    }

    // 2. Unset default `run_state.key_reference` refused when sealing in a group.
    let started_default = lead
        .call("run.start", json!({ "run_id": "refused-default-kek" }))
        .await;
    assert!(
        started_default.get("result").is_some(),
        "bare start: {started_default}"
    );
    let seal_refused = lead
        .call(
            "test.seal",
            json!({ "run_id": "refused-default-kek", "value": "cannot-use-local-default" }),
        )
        .await;
    assert_eq!(
        seal_refused["error"]["data"]["code"],
        json!(SECRET_PROVIDER_NOT_SHARED.name),
        "default local-only key_reference must be refused when sealing in a group: {seal_refused}"
    );
    let _ = lead
        .call("run.finish", json!({ "run_id": "refused-default-kek" }))
        .await;

    // 3. Rotating credentials (`secrets.resolve_each_use`) with local-only providers refused.
    for (raw, expected_provider) in [
        ("keychain:oauth/refresh", "keychain"),
        ("secretfile:oauth-refresh", "secretfile"),
    ] {
        let refused = lead
            .call(
                "run.start",
                json!({
                    "run_id": format!("refused-rot-{expected_provider}"),
                    "settings": {
                        "secrets": { "resolve_each_use": [raw] }
                    }
                }),
            )
            .await;
        assert_eq!(
            refused["error"]["data"]["code"],
            json!(SECRET_PROVIDER_NOT_SHARED.name),
            "rotating credential {raw} must be refused in a group: {refused}"
        );
        assert_eq!(
            refused["error"]["data"]["provider"],
            json!(expected_provider)
        );
        assert!(
            refused["error"]["data"]["fix"]
                .as_str()
                .unwrap()
                .contains("shared Secret provider")
        );
    }

    assert_local_only_resume_refusals(lead).await;
}

async fn assert_local_only_resume_refusals(lead: &mut Client) {
    // 4. `run.resume` with local-only `secrets.resolve_each_use` is also refused.
    for (raw, expected_provider) in [
        ("keychain:oauth/refresh", "keychain"),
        ("secretfile:oauth-refresh", "secretfile"),
    ] {
        let refused = lead
            .call(
                "run.resume",
                json!({
                    "run_id": format!("refused-resume-rot-{expected_provider}"),
                    "settings": {
                        "secrets": { "resolve_each_use": [raw] }
                    }
                }),
            )
            .await;
        assert_eq!(
            refused["error"]["data"]["code"],
            json!(SECRET_PROVIDER_NOT_SHARED.name),
            "run.resume rotating credential {raw} must be refused in a group: {refused}"
        );
        assert_eq!(
            refused["error"]["data"]["provider"],
            json!(expected_provider)
        );
    }
}

async fn assert_vault_positive_control(
    lead: &mut Client,
    member: &mut Client,
    vault_address: &str,
    observed_rotating: &Arc<Mutex<Vec<String>>>,
) {
    let changes = json!({
        "changes": [
            { "key": "run_state.key_reference", "value": "vault:secret/group#kek" },
            { "key": "secret_providers.vault.address", "value": vault_address },
        ]
    });
    let wrote = lead.call("config.user_write", changes.clone()).await;
    assert!(wrote.get("result").is_some(), "config.user_write: {wrote}");
    let wrote_member = member.call("config.user_write", changes).await;
    assert!(
        wrote_member.get("result").is_some(),
        "member config.user_write: {wrote_member}"
    );

    let started = member
        .call(
            "run.start",
            json!({
                "run_id": "group-vault-run",
                "group_member": "member-b",
                "settings": {
                    "secrets": {
                        "resolve_each_use": ["vault:secret/group#rotating"]
                    }
                }
            }),
        )
        .await;
    assert!(
        started.get("result").is_some(),
        "vault run.start: {started}"
    );

    // Rotating credential resolves fresh values from Vault on each use.
    for _ in 0..2 {
        let rot = member
            .call(
                "test.resolve_rotating",
                json!({ "run_id": "group-vault-run", "reference": "vault:secret/group#rotating" }),
            )
            .await;
        assert_eq!(rot["result"]["resolved"], json!(true), "{rot}");
    }
    let seen = observed_rotating.lock().clone();
    assert_eq!(seen.len(), 2);
    assert_ne!(
        seen[0], seen[1],
        "rotating credential must fetch fresh value on each use"
    );

    // Seal on member-b, then leave so the Run hands off over the peer link to Lead.
    let sealed = member
        .call(
            "test.seal",
            json!({ "run_id": "group-vault-run", "value": "moved-between-group-members" }),
        )
        .await;
    assert!(sealed.get("result").is_some(), "test.seal: {sealed}");

    let left = member.call("group.leave", json!({})).await;
    assert!(left.get("result").is_some(), "group.leave: {left}");
    assert_eq!(
        left["result"]["handed_off"],
        json!(["group-vault-run"]),
        "member-b must hand off group-vault-run to lead on leave: {left}"
    );

    let opened = lead
        .call("test.open", json!({ "run_id": "group-vault-run" }))
        .await;
    assert_eq!(
        opened["result"]["value"],
        json!("moved-between-group-members"),
        "moved run must open on Lead with shared Vault KEK: {opened}"
    );
    let _ = lead
        .call("run.finish", json!({ "run_id": "group-vault-run" }))
        .await;
}

/// In a Daemon group, `run_state.key_reference` and rotating credentials
/// (`secrets.resolve_each_use`) refuse `keychain:` and `secretfile:` with
/// `secret_provider_not_shared` naming a shared Secret provider as the fix;
/// a shared provider (the loopback Vault stand-in) works, and a Run sealed
/// on one Group member and moved by Checkpoint to another opens there.
///
/// Covers: `story:4-63`, `error:secret_provider_not_shared`, `setting:run_state.key_reference`, `setting:secrets.resolve_each_use`
#[test]
fn daemon_group_refuses_local_only_secret_providers_and_moves_vault_sealed_run_across_members() {
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    let vault_port = start_vault_stand_in(&runtime);
    let vault_address = format!("http://127.0.0.1:{vault_port}");

    let lead_env = TestEnv::new();
    let member_env = TestEnv::new();
    allow_per_daemon_politeness(&lead_env);
    allow_per_daemon_politeness(&member_env);
    let user_settings = format!("secret_providers.vault.address = \"{vault_address}\"\n");
    lead_env.user_configuration(&user_settings);
    member_env.user_configuration(&user_settings);

    runtime.block_on(async {
        let sealed_slot = Arc::new(Mutex::new(None));
        let observed_rotating = Arc::new(Mutex::new(Vec::new()));
        let lead_engine = build_engine(Arc::clone(&sealed_slot), Arc::clone(&observed_rotating));
        let member_engine = build_engine(Arc::clone(&sealed_slot), Arc::clone(&observed_rotating));

        let (lead_net, lead_dialer) = transport::in_memory();
        let (member_net, member_dialer) = transport::in_memory();
        let lead_task = tokio::spawn({
            let deps = dependencies_for(&lead_env, Some(VAULT_TOKEN));
            async move {
                lead_engine
                    .run_attached(Network::InMemory(lead_net), deps)
                    .await
            }
        });
        let member_task = tokio::spawn({
            let deps = dependencies_for(&member_env, Some(VAULT_TOKEN));
            async move {
                member_engine
                    .run_attached(Network::InMemory(member_net), deps)
                    .await
            }
        });

        let mut lead = Client::new(lead_dialer.connect().await.unwrap());
        let mut member = Client::new(member_dialer.connect().await.unwrap());
        lead.hello().await;
        member.hello().await;

        form_two_member_group(&mut lead, &mut member).await;
        assert_local_only_refusals(&mut lead, &lead_env).await;
        assert_vault_positive_control(&mut lead, &mut member, &vault_address, &observed_rotating)
            .await;

        drop(member);
        drop(lead);
        let _ = tokio::time::timeout(Duration::from_secs(5), member_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), lead_task).await;
    });
}

/// On a single machine (outside a Daemon group), `run_state.key_reference`
/// still defaults to the encrypted local file (when no OS keychain is
/// present) and seals/opens/resumes normally.
///
/// Covers: `story:4-63`, `setting:run_state.key_reference`
#[test]
fn single_machine_still_defaults_to_encrypted_local_file_key() {
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    let env = TestEnv::new();

    runtime.block_on(async {
        let sealed_slot = Arc::new(Mutex::new(None));
        let engine = build_engine(sealed_slot, Arc::new(Mutex::new(Vec::new())));
        let (net, dialer) = transport::in_memory();
        let task = tokio::spawn({
            let deps = dependencies_for(&env, None);
            async move { engine.run_attached(Network::InMemory(net), deps).await }
        });
        let mut client = Client::new(dialer.connect().await.unwrap());
        client.hello().await;

        let started = client
            .call("run.start", json!({ "run_id": "single-machine-run" }))
            .await;
        assert!(started.get("result").is_some(), "run.start: {started}");

        let sealed = client
            .call(
                "test.seal",
                json!({ "run_id": "single-machine-run", "value": "single-machine-secret" }),
            )
            .await;
        assert!(sealed.get("result").is_some(), "test.seal: {sealed}");

        let opened = client
            .call("test.open", json!({ "run_id": "single-machine-run" }))
            .await;
        assert_eq!(opened["result"]["value"], json!("single-machine-secret"));

        let _ = client
            .call("run.finish", json!({ "run_id": "single-machine-run" }))
            .await;
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    });
}

async fn start_attached_with_key(
    env: &TestEnv,
    sealed_slot: Arc<Mutex<Option<Sealed>>>,
    kek: Option<&str>,
) -> (Client, tokio::task::JoinHandle<()>) {
    let engine = build_engine(sealed_slot, Arc::new(Mutex::new(Vec::new())));
    let (net, dialer) = transport::in_memory();
    let mut deps = dependencies_for(env, None);
    if let Some(kek) = kek {
        deps.environment
            .insert(OsString::from("GF_TEST_CP_KEY"), OsString::from(kek));
    }
    let task = tokio::spawn(async move {
        let _ = engine.run_attached(Network::InMemory(net), deps).await;
    });
    let mut client = Client::new(dialer.connect().await.unwrap());
    client.hello().await;
    if kek.is_some() {
        let wrote = client
            .call(
                "config.user_write",
                json!({
                    "changes": [{ "key": "run_state.key_reference", "value": "env:GF_TEST_CP_KEY" }]
                }),
            )
            .await;
        assert!(wrote.get("result").is_some(), "config.user_write: {wrote}");
    }
    (client, task)
}

/// A sealed Run checkpointed on one home resumes on another home only when
/// the same key-encryption key is supplied via `run_state.key_reference`;
/// without the key, `run.resume` is refused with `secret_unavailable`.
///
/// Covers: `story:4-66`
#[test]
fn checkpoint_resumes_on_another_home_only_with_run_state_key_reference() {
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (first, second) = (TestEnv::new(), TestEnv::new());
    let checkpoint = first.folder().join("moved.sqlite");
    let copied = second.folder().join("moved.sqlite");

    runtime.block_on(async {
        let sealed_slot = Arc::new(Mutex::new(None));

        // 1. Seal a value on `first`, checkpoint it, and finish the Run.
        let (mut client1, task1) =
            start_attached_with_key(&first, Arc::clone(&sealed_slot), Some(VAULT_KEK)).await;
        let started = client1
            .call("run.start", json!({ "run_id": "sealed" }))
            .await;
        assert!(started.get("result").is_some(), "run.start: {started}");
        let sealed = client1
            .call(
                "test.seal",
                json!({ "run_id": "sealed", "value": "moved-between-homes" }),
            )
            .await;
        assert!(sealed.get("result").is_some(), "test.seal: {sealed}");
        let cp = client1
            .call(
                "run.checkpoint",
                json!({ "run_id": "sealed", "location": checkpoint.display().to_string() }),
            )
            .await;
        assert!(cp.get("result").is_some(), "run.checkpoint: {cp}");
        let _ = client1
            .call("run.finish", json!({ "run_id": "sealed" }))
            .await;
        drop(client1);
        let _ = tokio::time::timeout(Duration::from_secs(5), task1).await;

        std::fs::copy(&checkpoint, &copied).unwrap();

        // 2. Without the key on `second`, resuming the sealed Checkpoint fails with `secret_unavailable`.
        let (mut client2, task2) =
            start_attached_with_key(&second, Arc::clone(&sealed_slot), None).await;
        let refused = client2
            .call(
                "run.resume",
                json!({ "run_id": "sealed", "checkpoint": copied.display().to_string() }),
            )
            .await;
        assert_eq!(
            refused["error"]["data"]["code"],
            json!("secret_unavailable"),
            "expected secret_unavailable without key: {refused}"
        );
        drop(client2);
        let _ = tokio::time::timeout(Duration::from_secs(5), task2).await;

        // 3. With the same key via `run_state.key_reference`, resuming succeeds and opens the value.
        let (mut client3, task3) =
            start_attached_with_key(&second, sealed_slot, Some(VAULT_KEK)).await;
        let resumed = client3
            .call(
                "run.resume",
                json!({ "run_id": "sealed", "checkpoint": copied.display().to_string() }),
            )
            .await;
        assert!(resumed.get("result").is_some(), "run.resume: {resumed}");
        let opened = client3
            .call("test.open", json!({ "run_id": "sealed" }))
            .await;
        assert_eq!(
            opened["result"]["value"],
            json!("moved-between-homes"),
            "sealed value must open after cross-home resume: {opened}"
        );
        let _ = client3
            .call("run.finish", json!({ "run_id": "sealed" }))
            .await;
        drop(client3);
        let _ = tokio::time::timeout(Duration::from_secs(5), task3).await;
    });
}
