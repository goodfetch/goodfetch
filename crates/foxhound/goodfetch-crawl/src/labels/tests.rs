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

/// A Label declaring only `secrets.placeholders` or `session.http_credentials`
/// under a Run Saved identity gets its own isolated pool while inheriting the
/// Run's login, `session.source`, and Saved-identity proxy-tier pinning (B3, B1).
///
/// Covers: `story:8-236`, `setting:session.source`, `setting:secrets.placeholders`
#[test]
fn label_with_secrets_or_http_credentials_inherits_run_saved_identity_login() {
    use std::collections::BTreeSet;

    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::settings::SettingsLayer;
    use goodfetch_session_pool::PoolKey;

    use super::{Declared, Fragments};

    let run_settings = resolve(
        &Layers {
            run: Values::read(
                SettingsLayer::Run,
                json!({
                    "session": {
                        "source": { "kind": "saved_identity", "name": "alice" }
                    }
                })
                .as_object()
                .unwrap(),
                Product::Foxhound,
            )
            .unwrap(),
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();

    let labels = BTreeMap::from([
        (
            "secret_lbl".to_owned(),
            LabelDeclaration {
                payload: None,
                settings: json!({
                    "secrets": {
                        "placeholders": {
                            "tok": { "reference": "env:TOK", "domains": ["scope.test"] }
                        }
                    }
                })
                .as_object()
                .cloned()
                .unwrap(),
            },
        ),
        (
            "fresh_lbl".to_owned(),
            LabelDeclaration {
                payload: None,
                settings: json!({ "session": { "source": null } })
                    .as_object()
                    .cloned()
                    .unwrap(),
            },
        ),
    ]);

    let declared = Declared::of(&labels, Fragments::default(), &run_settings).unwrap();
    let secret_pool = PoolKey::Label("secret_lbl".to_owned());
    let fresh_pool = PoolKey::Label("fresh_lbl".to_owned());

    assert_eq!(declared.pool("secret_lbl"), secret_pool);
    assert_eq!(declared.pool_source_at(&secret_pool, Some(0)), None);
    assert!(declared.login("secret_lbl").is_some());
    assert!(declared.pool_holds_login(&secret_pool));
    assert_eq!(declared.pool_source_at(&fresh_pool, Some(0)), Some(None));
    assert!(declared.login("fresh_lbl").is_none());
    assert!(!declared.pool_holds_login(&fresh_pool));
    assert_eq!(
        declared.saved_identity_pools(&run_settings),
        BTreeSet::from([PoolKey::Run, secret_pool])
    );
}
