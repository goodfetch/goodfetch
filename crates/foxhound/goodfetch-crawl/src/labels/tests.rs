//! Covers: story:5-118

use std::collections::BTreeMap;

use goodfetch_protocol::foxhound::crawl::LabelDeclaration;
use rusqlite::Connection;
use serde_json::json;

use super::{TABLES, read, record};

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

    record(&connection, &declared).unwrap();

    assert_eq!(read(&connection).unwrap(), declared);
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

    record(&connection, &declared).unwrap();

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
    // Redacted rows still parse as valid LabelDeclarations for sync reopen_check.
    let parsed = read(&connection).unwrap();
    assert_eq!(parsed.len(), 4);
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
