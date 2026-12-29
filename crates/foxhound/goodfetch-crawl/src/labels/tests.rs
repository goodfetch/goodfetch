//! Covers: story:5-118

use std::collections::BTreeMap;

use goodfetch_protocol::foxhound::crawl::LabelDeclaration;
use rusqlite::Connection;
use serde_json::json;

use super::{
    TABLES, has_sensitive, open_raw, read_for_reopen, read_raw, record_with_sealed,
    seal_map_initial,
};

/// The Labels a crawl's start declared read back as they were, so a
/// resumed crawl forces the same Label's tier again.
#[test]
fn the_declared_labels_read_back_as_the_start_recorded_them() {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let connection = Connection::open_in_memory().unwrap();
    for statement in TABLES.statements {
        connection.execute_batch(statement).unwrap();
    }
    let declared = BTreeMap::from([
        (
            "list".to_owned(),
            LabelDeclaration {
                payload: Some(json!({ "type": "object" })),
                settings: json!({ "fetch": { "tier": "http" } })
                    .as_object()
                    .cloned()
                    .unwrap(),
            },
        ),
        ("page".to_owned(), LabelDeclaration::default()),
    ]);

    record_with_sealed(&connection, &declared, &BTreeMap::new()).unwrap();

    assert_eq!(read_for_reopen(&connection).unwrap().unwrap(), declared);
}

/// A Label declaring `"login"` in its settings gives its own pool a login so
/// `Declared::pool_holds_login` matches `Declared::login` (even when `source_at`
/// returns `Some(None)`).
///
/// Covers: story:6-255
#[test]
fn label_declaring_login_step_marks_pool_as_holding_a_login() {
    use goodfetch_session_pool::{LabelPools, PoolKey};

    use super::Declared;

    let labels = BTreeMap::from([
        (
            "account".to_owned(),
            LabelDeclaration {
                payload: None,
                settings: json!({ "login": { "url": "https://app.test/login" } })
                    .as_object()
                    .cloned()
                    .unwrap(),
            },
        ),
        ("public".to_owned(), LabelDeclaration::default()),
    ]);
    let pools = LabelPools::of(&labels).unwrap();
    let declared = Declared {
        pools,
        ..Declared::default()
    };

    assert!(declared.login("account").is_some());
    assert!(declared.pool_holds_login(&PoolKey::Label("account".to_owned())));
    assert!(declared.login("public").is_none());
    assert!(!declared.pool_holds_login(&PoolKey::Run));
}

/// `labels::record` never writes raw `cookie_header` secrets (nested or dotted,
/// under `session.source` or `session.pool.sources`) or `cdp_url` tokens in
/// plaintext into SQLite `labels.declaration` (ADR 0015, ADR 0056; #1615).
///
/// Covers: `story:5-136`, `setting:session.source`
#[test]
fn record_redacts_cookie_header_and_cdp_url_in_plaintext_labels_table() {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to inspect persisted labels column"
    )]
    let connection = Connection::open_in_memory().unwrap();
    for statement in TABLES.statements {
        connection.execute_batch(statement).unwrap();
    }
    let secret_nested = "sid=nested-secret-cookie-1";
    let secret_dotted = "sid=dotted-secret-cookie-2";
    let secret_pool = "sid=pool-secret-cookie-3";
    let secret_cdp = "wss://provider.example/connect?token=cdp-secret-4";

    let declared = BTreeMap::from([
        (
            "nested".to_owned(),
            LabelDeclaration {
                payload: None,
                settings: json!({
                    "session": {
                        "source": {
                            "kind": "cookie_header",
                            "header": secret_nested,
                            "domain": "example.com",
                        }
                    }
                })
                .as_object()
                .cloned()
                .unwrap(),
            },
        ),
        (
            "dotted".to_owned(),
            LabelDeclaration {
                payload: None,
                settings: json!({
                    "session.source": {
                        "kind": "cookie_header",
                        "header": secret_dotted,
                        "domain": "example.com",
                    }
                })
                .as_object()
                .cloned()
                .unwrap(),
            },
        ),
        (
            "pool".to_owned(),
            LabelDeclaration {
                payload: None,
                settings: json!({
                    "session": {
                        "pool": {
                            "sources": [
                                {
                                    "kind": "cookie_header",
                                    "header": secret_pool,
                                    "domain": "example.com",
                                }
                            ]
                        }
                    }
                })
                .as_object()
                .cloned()
                .unwrap(),
            },
        ),
        (
            "borrowed".to_owned(),
            LabelDeclaration {
                payload: None,
                settings: json!({
                    "session": {
                        "source": {
                            "kind": "cdp_url",
                            "url": secret_cdp,
                            "domains": ["example.com"],
                        }
                    }
                })
                .as_object()
                .cloned()
                .unwrap(),
            },
        ),
    ]);

    record_with_sealed(&connection, &declared, &BTreeMap::new()).unwrap();

    let stored: Vec<String> = connection
        .prepare_cached("SELECT declaration FROM labels ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let joined = stored.join("\n");
    assert!(
        !joined.contains(secret_nested),
        "labels.declaration leaked nested cookie_header secret: {joined}"
    );
    assert!(
        !joined.contains(secret_dotted),
        "labels.declaration leaked dotted cookie_header secret: {joined}"
    );
    assert!(
        !joined.contains(secret_pool),
        "labels.declaration leaked pool cookie_header secret: {joined}"
    );
    assert!(
        !joined.contains(secret_cdp),
        "labels.declaration leaked cdp_url secret: {joined}"
    );
    // Redacted rows still parse as valid LabelDeclarations (while `read_for_reopen`
    // fails closed when `sealed_declaration` is NULL).
    let parsed: BTreeMap<String, LabelDeclaration> = read_raw(&connection)
        .unwrap()
        .into_iter()
        .map(|(name, decl, _)| (name, serde_json::from_str(&decl).unwrap()))
        .collect();
    assert_eq!(parsed.len(), 4);
    assert!(
        read_for_reopen(&connection).unwrap().is_err(),
        "read_for_reopen must fail closed on unsealed redacted sensitive rows"
    );
    let pools = goodfetch_session_pool::LabelPools::of(&parsed).unwrap();
    assert!(
        pools
            .source(&goodfetch_session_pool::PoolKey::Label("nested".to_owned()))
            .is_some()
    );
    assert!(
        pools
            .source(&goodfetch_session_pool::PoolKey::Label(
                "borrowed".to_owned()
            ))
            .is_some()
    );
}

/// `labels::open_raw` fails closed whenever a persisted Label row has
/// `sealed_declaration = NULL` and a redacted sensitive `cookie_header`
/// (nested, dotted, or inside `session.pool.sources`) or `cdp_url`, while
/// allowing non-sensitive rows and rows sealed atomically via
/// `Start::initialize_sealed` (ADR 0015; #1615).
///
/// Covers: `story:5-136`, `story:6-255`, `setting:session.source`
#[test]
fn open_raw_fails_closed_for_unsealed_sensitive_labels_and_opens_atomically_sealed_rows() {
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::runs::{self, EndedBy, Start, Started};
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_engine::{
        CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine, Handler,
        Identity,
    };
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
    };
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::run::{RunId, RunKind, Tags};
    use goodfetch_test_support::TestEnv;
    use serde_json::Value;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    const CHECK_OPEN_RAW: Operation = Operation {
        name: "test.check_open_raw",
        description: "Checks atomic initial sealing and fail-closed labels::open_raw.",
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

    let sensitive_cases = vec![
        (
            "nested",
            LabelDeclaration {
                payload: None,
                settings: json!({
                    "session": {
                        "source": {
                            "kind": "cookie_header",
                            "header": "sid=nested-secret",
                            "domain": "example.com",
                        }
                    }
                })
                .as_object()
                .cloned()
                .unwrap(),
            },
        ),
        (
            "dotted",
            LabelDeclaration {
                payload: None,
                settings: json!({
                    "session.source": {
                        "kind": "cookie_header",
                        "header": "sid=dotted-secret",
                        "domain": "example.com",
                    }
                })
                .as_object()
                .cloned()
                .unwrap(),
            },
        ),
        (
            "pool",
            LabelDeclaration {
                payload: None,
                settings: json!({
                    "session": {
                        "pool": {
                            "sources": [{
                                "kind": "cookie_header",
                                "header": "sid=pool-secret",
                                "domain": "example.com",
                            }]
                        }
                    }
                })
                .as_object()
                .cloned()
                .unwrap(),
            },
        ),
        (
            "borrowed",
            LabelDeclaration {
                payload: None,
                settings: json!({
                    "session": {
                        "source": {
                            "kind": "cdp_url",
                            "url": "wss://provider.example/connect?token=secret",
                            "domains": ["example.com"],
                        }
                    }
                })
                .as_object()
                .cloned()
                .unwrap(),
            },
        ),
    ];

    let env = TestEnv::new();
    let home = env.home().to_owned();
    let cases = sensitive_cases.clone();
    let engine = Engine::new(
        Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("0.0.0").unwrap(),
            channel: Channel::CratesIo,
        },
        &Composition::default()
            .with(goodfetch_engine::contribution())
            .with(
                Contribution::new("test")
                    .with_run_state_tables(TABLES)
                    .with_handler(Handler::new(
                        &CHECK_OPEN_RAW,
                        move |_params: Value, context: CallContext| {
                            let cases = cases.clone();
                            async move {
                                let mut declared = BTreeMap::from([(
                                    "public".to_owned(),
                                    LabelDeclaration::default(),
                                )]);
                                for (name, decl) in &cases {
                                    declared.insert((*name).to_owned(), decl.clone());
                                }
                                assert!(has_sensitive(&declared));
                                assert!(!has_sensitive(&BTreeMap::from([(
                                    "public".to_owned(),
                                    LabelDeclaration::default(),
                                )])));

                                // 1. Atomic 1-Tx initial sealing commits run_key + sealed labels.
                                let declared_init = declared.clone();
                                let Started::New(run) = context
                                    .runs()
                                    .start(Start {
                                        run_id: Some(RunId::parse("atomic-seal-unit").unwrap()),
                                        tags: Tags::default(),
                                        kind: RunKind::Crawl,
                                        needs: Product::Foxhound,
                                        inputs: BTreeMap::new(),
                                        ended_by: EndedBy::Driver,
                                        initialize: None,
                                        initialize_sealed: Some(Box::new(move |sealer| {
                                            let ciphertexts =
                                                seal_map_initial(sealer, &declared_init)?;
                                            Ok(Box::new(move |connection: &Connection| {
                                                record_with_sealed(
                                                    connection,
                                                    &declared_init,
                                                    &ciphertexts,
                                                )
                                            }))
                                        })),
                                        policy_version: None,
                                        weakened: Vec::new(),
                                        binding: None,
                                        clean_up_digest: None,
                                        checkpoint_interval: None,
                                        timeout: None,
                                        settings: None,
                                        detached: false,
                                    })
                                    .await
                                    .map_err(goodfetch_engine::run::start_error)?
                                else {
                                    panic!("expected fresh Run");
                                };

                                // Sealed rows open cleanly with real secrets intact.
                                let rows = run.state.read(read_raw).await.unwrap();
                                let opened = open_raw(rows.clone(), &run.keys).await.unwrap();
                                assert_eq!(opened, declared);

                                // Non-sensitive row with `sealed = None` opens cleanly.
                                let public_only: Vec<_> = rows
                                    .iter()
                                    .filter(|(name, _, _)| name == "public")
                                    .cloned()
                                    .collect();
                                assert_eq!(
                                    open_raw(public_only, &run.keys).await.unwrap().len(),
                                    1
                                );

                                // Every sensitive form with `sealed = None` MUST fail closed.
                                for (name, _) in &cases {
                                    let tampered: Vec<_> = rows
                                        .iter()
                                        .filter(|(n, _, _)| n == name)
                                        .map(|(n, decl, _)| (n.clone(), decl.clone(), None))
                                        .collect();
                                    let err = open_raw(tampered, &run.keys)
                                        .await
                                        .expect_err("unsealed sensitive row must fail closed");
                                    assert!(
                                        err.contains("redacted sensitive session source"),
                                        "unexpected error for `{name}`: {err}"
                                    );
                                }

                                run.end.end(runs::Ending::Finished(Vec::new())).await;
                                Ok::<_, CallError>(json!({ "ok": true }))
                            }
                        },
                    )),
            ),
    )
    .unwrap();

    #[expect(
        clippy::disallowed_methods,
        reason = "unit test runs in-process engine on test Clock and seeded Entropy"
    )]
    let dependencies = Dependencies {
        environment: BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(home),
        clock: Clock::system(),
        entropy: Entropy::seeded(1615),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    };

    goodfetch_test_support::runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let client = async {
            let (reader, mut writer) = dialer.connect().await.unwrap().split();
            let mut lines = BufReader::new(reader).lines();
            let hello = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "hello",
                "params": {
                    "protocol_version": "0.1",
                    "surface": "rust",
                    "needs": "foxhound",
                    "product_version": "0.0.0",
                },
            });
            writer
                .write_all(format!("{hello}\n").as_bytes())
                .await
                .unwrap();
            let _ = lines.next_line().await.unwrap().unwrap();

            let call = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": CHECK_OPEN_RAW.name,
                "params": {},
            });
            writer
                .write_all(format!("{call}\n").as_bytes())
                .await
                .unwrap();
            let reply: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(reply["result"], json!({ "ok": true }), "{reply}");
        };
        let (ran, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            client
        );
        ran.unwrap();
    });
}
