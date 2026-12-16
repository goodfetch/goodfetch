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
