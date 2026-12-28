//! A scope's own settings (ADR 0083): a key outside the scope is refused
//! with `setting_not_applicable` naming where it is set, and a Run's run
//! layer takes the Connection's values beneath its own.

use goodfetch_protocol::catalog::{Product, SettingScope};
use rstest::rstest;
use serde_json::{Map, Value, json};

use super::super::{SettingsError, beneath_connection, check_scope, split_connection_for_staging};

fn map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

/// What `check_scope` refuses `value` at `scope` with: its code, key and
/// fix.
fn refused(value: Value, scope: SettingScope) -> Option<(&'static str, String, String)> {
    match check_scope(&map(value), scope, Product::Foxhound) {
        Ok(()) => None,
        Err(error) => {
            let code = error.code();
            match error {
                SettingsError::NotApplicable { key, fix, .. } => Some((code, key, fix)),
                other => panic!("unexpected refusal {other:?}"),
            }
        }
    }
}

/// Covers: `story:11-70`, `setting:timeout.run`, `error:setting_not_applicable`
#[test]
fn a_runs_own_timeout_run_is_refused_and_named_on_the_connection() {
    let at_run = refused(json!({ "timeout": { "run": 60_000 } }), SettingScope::Run);
    let at_connection = refused(
        json!({ "timeout": { "run": 60_000 } }),
        SettingScope::Connection,
    );

    let (code, key, fix) = at_run.unwrap();
    assert_eq!(
        (code, key.as_str(), at_connection),
        ("setting_not_applicable", "timeout.run", None)
    );
    assert!(fix.contains("connect()"), "{fix}");
}

/// A Client's own bound set in a Run's, a Session's or a page's own
/// `settings` is refused, its fix naming `connect()`, where alone it takes
/// effect.
///
/// Covers: `story:11-70`, `setting:connection.max_pending_calls`, `setting:connection.max_queued_write_bytes`, `setting:connection.max_listener_queue`, `error:setting_not_applicable`
#[rstest]
fn a_clients_own_bound_is_refused_beneath_the_connection(
    #[values("max_pending_calls", "max_queued_write_bytes", "max_listener_queue")] bound: &str,
    #[values(SettingScope::Run, SettingScope::Session, SettingScope::Page)] scope: SettingScope,
) {
    let (code, key, fix) = refused(json!({ "connection": { bound: 5 } }), scope).unwrap();

    assert_eq!(
        (code, key),
        ("setting_not_applicable", format!("connection.{bound}"))
    );
    assert!(fix.contains("connect()"), "{fix}");
}

/// The Connection's own `settings` take a Client's own bound.
///
/// Covers: `setting:connection.max_pending_calls`, `setting:connection.max_queued_write_bytes`, `setting:connection.max_listener_queue`
#[rstest]
fn a_clients_own_bound_is_taken_by_the_connection(
    #[values("max_pending_calls", "max_queued_write_bytes", "max_listener_queue")] bound: &str,
) {
    assert_eq!(
        refused(
            json!({ "connection": { bound: 5 } }),
            SettingScope::Connection
        ),
        None
    );
}

/// A key no program's code sets passes the scope check, for the resolver
/// to refuse naming the layer and the file that set it.
///
/// Covers: `story:11-70`
#[rstest]
#[case::connection(SettingScope::Connection)]
#[case::run(SettingScope::Run)]
fn a_key_only_configuration_sets_is_left_to_the_resolver(#[case] scope: SettingScope) {
    assert_eq!(
        refused(json!({ "proxy": { "providers": {} } }), scope),
        None
    );
}

/// Covers: `story:11-70`
#[rstest]
#[case::connection(SettingScope::Connection)]
#[case::run(SettingScope::Run)]
fn a_key_the_scope_takes_passes(#[case] scope: SettingScope) {
    assert_eq!(
        refused(
            json!({ "timeout": { "navigation": 1_000 }, "content": { "extractor": "trafilatura" } }),
            scope
        ),
        None
    );
}

/// A Run's run layer: what it leaves out it inherits from its Connection,
/// its `null` clears and its value sets, and a value that is a table is
/// replaced whole, never merged field by field.
///
/// Covers: `story:11-72`
#[test]
fn a_run_takes_its_connections_values_beneath_its_own() {
    let connection = map(json!({
        "timeout": { "navigation": 1_000, "wait": 3_000 },
        "crawl": { "max_depth": 5, "domain_keys": { "a.test": "a", "b.test": "b" } },
    }));
    let run = map(json!({
        "timeout": { "wait": 4_000 },
        "crawl": { "max_depth": null, "domain_keys": { "c.test": "c" } },
    }));

    let layer = beneath_connection(&connection, &run, Product::Foxhound).unwrap();

    assert_eq!(
        Value::Object(layer),
        json!({
            "timeout.navigation": 1_000,
            "crawl.max_depth": null,
            "timeout.wait": 4_000,
            "crawl.domain_keys": { "c.test": "c" },
        })
    );
}

/// A crawl's Sinks are its Run's, set on the Run or its connection: a
/// Label, which only carries a site's identity (ADR 0093), refuses them.
///
/// Covers: `setting:sinks`, `error:setting_not_applicable`
#[test]
fn a_label_refuses_the_sinks_a_run_and_its_connection_take() {
    let sinks = || {
        json!({ "sinks": { "warehouse": {
            "type": "sqlite",
            "datasets": ["products"],
            "destination": "env:SINK_SQLITE_PATH",
        } } })
    };

    let at_label = refused(sinks(), SettingScope::Label).map(|(code, key, _)| (code, key));

    assert_eq!(
        (
            at_label,
            refused(sinks(), SettingScope::Run),
            refused(sinks(), SettingScope::Connection),
        ),
        (
            Some(("setting_not_applicable", "sinks".to_owned())),
            None,
            None
        )
    );
}

/// Covers: `story:11-72`
#[test]
fn a_run_on_a_connection_without_settings_keeps_its_own_as_given() {
    let run = map(json!({ "timeout": { "navigation": 1_000 } }));

    assert_eq!(
        beneath_connection(&Map::new(), &run, Product::Collie).unwrap(),
        run
    );
}

#[test]
fn staging_layer_validates_all_collie_keys_and_retains_only_download_keys() {
    let connection = map(json!({
        "egress": { "private_ranges": ["127.0.0.1/32"] },
        "timeout": { "secret": 5_000 },
        "mcp": { "profile": "crawl" },
    }));
    let run = map(json!({
        "checkpoint": { "object_storage": { "s3": { "endpoint": "http://127.0.0.1:9000" } } },
        "secrets": { "resolve_each_use": ["env:S3_KEY"] },
        "hooks": [{
            "name": "sample",
            "stage": "sample_crawled_page",
            "plugin": "sampler",
        }],
        "notifications": {
            "channels": {
                "ops": {
                    "type": "webhook",
                    "url": "env:WEBHOOK_URL",
                    "webhook": { "secret": "env:HOOK_SECRET" },
                    "events": ["sink_failed"],
                },
            },
        },
        "crawl": { "max_requests": 10 },
    }));

    let (kept_connection, kept_run) = split_connection_for_staging(&connection, &run).unwrap();
    assert_eq!(
        Value::Object(kept_connection),
        json!({
            "egress.private_ranges": ["127.0.0.1/32"],
            "timeout.secret": 5_000,
        })
    );
    assert_eq!(
        Value::Object(kept_run),
        json!({
            "checkpoint.object_storage.s3.endpoint": "http://127.0.0.1:9000",
            "secrets.resolve_each_use": ["env:S3_KEY"],
        })
    );

    let unknown = split_connection_for_staging(&Map::new(), &map(json!({ "no.such.key": 1 })))
        .expect_err("unknown key must fail immediately");
    assert_eq!(unknown.code(), "setting_unknown");

    let invalid = split_connection_for_staging(&Map::new(), &map(json!({ "hooks": "bad" })))
        .expect_err("malformed Collie value must fail immediately");
    assert_eq!(invalid.code(), "setting_invalid");
}
