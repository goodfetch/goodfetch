//! Which pool each Label draws from (spec #579's `session_pools`, in
//! process): each case declares Labels as `crawl.start` does and reads the
//! pool of each and the source its Sessions open from.

use std::collections::BTreeMap;

use goodfetch_protocol::foxhound::crawl::LabelDeclaration;
use goodfetch_protocol::settings::SETTING_INVALID;
use rstest::rstest;
use serde_json::{Value, json};

use super::{LabelPools, PoolKey};

fn declared(settings: &Value) -> BTreeMap<String, LabelDeclaration> {
    BTreeMap::from([(
        "account".to_owned(),
        LabelDeclaration {
            payload: None,
            settings: settings.as_object().unwrap().clone(),
        },
    )])
}

/// Covers: `story:5-136`
#[rstest]
#[case::session_source(json!({ "session": { "source": null } }), true)]
#[case::session_pool_sources(json!({ "session": { "pool": { "sources": [{ "kind": "saved_identity", "name": "alice" }] } } }), true)]
#[case::http_credentials(json!({ "session": { "http_credentials": { "user": "a" } } }), true)]
#[case::a_secret(json!({ "secrets": { "api": { "ref": "env:API" } } }), true)]
#[case::secret_placeholders_nested(json!({ "secrets": { "placeholders": { "api": { "reference": "env:API", "domains": ["example.com"] } } } }), true)]
#[case::secret_placeholders_dotted(json!({ "secrets.placeholders": { "api": { "reference": "env:API", "domains": ["example.com"] } } }), true)]
#[case::a_login_step(json!({ "login": { "url": "https://shop.test/login" } }), true)]
#[case::a_page_check(json!({ "session": { "page_check": { "expected_page": "main" } } }), false)]
#[case::a_test_id_attribute(json!({ "locator": { "test_id_attribute": "data-qa" } }), false)]
#[case::a_fetch_tier(json!({ "fetch": { "tier": "browser" } }), false)]
#[case::nothing(json!({}), false)]
fn a_label_that_sets_what_a_login_rests_on_gets_a_pool_of_its_own(
    #[case] settings: Value,
    #[case] own: bool,
) {
    let pools = LabelPools::of(&declared(&settings)).unwrap();

    let pool = (pools.pool("account"), pools.pool("public"));

    let expected = if own {
        PoolKey::Label("account".to_owned())
    } else {
        PoolKey::Run
    };
    assert_eq!(pool, (expected, PoolKey::Run));
}

/// Covers: `story:5-136`
#[rstest]
#[case::fresh(json!(null), json!({ "own": true, "source": null }))]
#[case::a_cdp_url(
    json!({ "kind": "cdp_url", "url": "http://127.0.0.1:9222" }),
    json!({ "own": true, "source": { "kind": "cdp_url", "url": "http://127.0.0.1:9222" } })
)]
fn a_labels_pool_opens_its_sessions_from_its_own_session_source(
    #[case] source: Value,
    #[case] expected: Value,
) {
    let pools = LabelPools::of(&declared(&json!({ "session": { "source": source } }))).unwrap();

    let (own, runs) = (
        pools.source(&PoolKey::Label("account".to_owned())),
        pools.source(&PoolKey::Run),
    );

    let own = own.map(|source| json!({ "own": true, "source": source }));
    assert_eq!((own, runs.is_none()), (Some(expected), true));
}

/// Covers: `story:5-136`
#[test]
fn a_labels_session_source_that_is_no_source_is_invalid() {
    let refused = LabelPools::of(&declared(
        &json!({ "session": { "source": { "kind": "nowhere" } } }),
    ));

    assert_eq!(
        refused.map(drop).map_err(|error| error.code().to_owned()),
        Err(SETTING_INVALID.name.to_owned())
    );
}

/// A Label's `session.source` meets the registrable-domain check (ADRs 0056
/// and 0117): a domain below its registrable domain is refused with
/// `setting_invalid` at layer `run`, naming the Label in the message and the
/// registrable domain in `fix`.
///
/// Covers: `story:5-136`, `setting:session.source`, `error:setting_invalid`
#[test]
fn a_labels_session_source_below_its_registrable_domain_is_refused() {
    let error = LabelPools::of(&declared(&json!({
        "session": {
            "source": {
                "kind": "state_file",
                "path": "/tmp/state.json",
                "domains": ["www.example.com"],
            }
        }
    })))
    .expect_err("subdomain in Label session.source.domains must be refused");

    let data = error.details().unwrap();
    assert_eq!(
        (
            error.code(),
            error.message().contains("account"),
            data["key"].clone(),
            data["layer"].clone(),
            data["fix"]
                .as_str()
                .unwrap_or_default()
                .contains("example.com"),
        ),
        (
            SETTING_INVALID.name,
            true,
            json!("session.source"),
            json!("run"),
            true,
        ),
        "{}\n{data:?}",
        error.message()
    );
}

/// A Label's `session.source` whose `domains` are registrable domains, IP
/// addresses, or hosts the Public Suffix List gives none opens its pool.
///
/// Covers: `story:5-136`, `setting:session.source`
#[rstest]
#[case::registrable_domain("example.com")]
#[case::ip_address("127.0.0.1")]
#[case::no_psl_registrable_domain("localhost")]
fn a_labels_session_source_with_allowed_domains_opens_its_pool(#[case] domain: &str) {
    let pools = LabelPools::of(&declared(&json!({
        "session": {
            "source": {
                "kind": "state_file",
                "path": "/tmp/state.json",
                "domains": [domain],
            }
        }
    })))
    .unwrap();

    assert!(
        pools
            .source(&PoolKey::Label("account".to_owned()))
            .flatten()
            .is_some()
    );
}

/// A Label's own pool holds a login when its Sessions open from a
/// `session.source` or it declares a `login` of its own, which logs in
/// through the browser; a fresh source, HTTP credentials or a secret alone
/// hold none, and the Run's pool is the Run's settings' to say (#2418).
/// The Label's `settings` set it, so its origin is `settings` (ADR 0083).
///
/// Covers: `setting:session.source`
#[rstest]
#[case::a_saved_identity(
    json!({ "session": { "source": { "kind": "saved_identity", "name": "shop" } } }),
    Some(json!({ "key": "session.source", "value": { "kind": "saved_identity", "name": "shop" }, "layer": "run", "origin": "settings" }))
)]
#[case::a_login_step(
    json!({ "login": { "url": "https://shop.test/login" } }),
    Some(json!({ "key": "login", "value": { "url": "https://shop.test/login" }, "layer": "run", "origin": "settings" }))
)]
#[case::a_fresh_source(json!({ "session": { "source": null } }), None)]
#[case::http_credentials(json!({ "session": { "http_credentials": { "user": "a" } } }), None)]
#[case::a_secret(json!({ "secrets": { "api": { "ref": "env:API" } } }), None)]
fn a_labels_pool_holds_a_login_from_its_source_or_its_login_step(
    #[case] settings: Value,
    #[case] expected: Option<Value>,
) {
    let pools = LabelPools::of(&declared(&settings)).unwrap();

    let held = (
        pools.login(&PoolKey::Label("account".to_owned())),
        pools.login(&PoolKey::Run),
    );

    let own = held.0.map(|login| serde_json::to_value(login).unwrap());
    assert_eq!((own, held.1), (expected, None));
}

/// Covers: `story:6-252`, `story:6-253`, `setting:session.pool.sources`
#[test]
fn session_pool_sources_rotates_in_turn_on_both_run_and_label_pools() {
    use goodfetch_protocol::settings::session_source::SessionSource;

    let alice = SessionSource::SavedIdentity {
        name: "alice".to_owned(),
    };
    let bob = SessionSource::SavedIdentity {
        name: "bob".to_owned(),
    };
    let carol = SessionSource::SavedIdentity {
        name: "carol".to_owned(),
    };
    let dave = SessionSource::SavedIdentity {
        name: "dave".to_owned(),
    };
    let pools = LabelPools::of(&declared(&json!({
        "session": {
            "pool": {
                "sources": [
                    { "kind": "saved_identity", "name": "carol" },
                    { "kind": "saved_identity", "name": "dave" },
                ]
            }
        }
    })))
    .unwrap()
    .with_run_sources(vec![alice.clone(), bob.clone()]);

    let run = PoolKey::Run;
    let label = PoolKey::Label("account".to_owned());
    assert_eq!(
        (
            pools.source_at(&run, Some(0)),
            pools.source_at(&run, Some(1)),
            pools.source_at(&run, Some(2)),
            pools.source_at(&label, Some(0)),
            pools.source_at(&label, Some(1)),
            pools.source_at(&label, Some(2)),
            pools.login(&label).map(|limit| limit.key.as_str()),
        ),
        (
            Some(Some(alice.clone())),
            Some(Some(bob)),
            Some(Some(alice)),
            Some(Some(carol.clone())),
            Some(Some(dave)),
            Some(Some(carol)),
            Some("session.pool.sources"),
        )
    );
}

/// Covers: `story:6-252`, `setting:session.pool.sources`, `error:setting_invalid`
#[test]
fn a_labels_session_pool_sources_below_its_registrable_domain_is_refused() {
    let error = LabelPools::of(&declared(&json!({
        "session": {
            "pool": {
                "sources": [{
                    "kind": "state_file",
                    "path": "/tmp/state.json",
                    "domains": ["www.example.com"],
                }]
            }
        }
    })))
    .expect_err("subdomain in Label session.pool.sources must be refused");

    let data = error.details().unwrap();
    assert_eq!(
        (error.code(), data["key"].clone(), data["layer"].clone()),
        (
            SETTING_INVALID.name,
            json!("session.pool.sources"),
            json!("run")
        ),
        "{}\n{data:?}",
        error.message()
    );
}

/// Covers: `story:6-252`, `story:6-254`, `setting:session.pool.sources`, `error:setting_invalid`
#[test]
fn a_labels_multi_entry_session_pool_sources_refuses_exempt_sources_and_allows_single_entry() {
    for list in [
        json!([
            { "kind": "saved_identity", "name": "alice" },
            { "kind": "profile_directory", "path": "/tmp/profile", "browser": "chrome", "domains": ["example.com"] }
        ]),
        json!([
            { "kind": "profile_directory", "path": "/tmp/profile", "browser": "chrome", "domains": ["example.com"] },
            { "kind": "cdp_url", "url": "ws://127.0.0.1:9222/devtools/browser/1", "domains": ["example.com"] }
        ]),
    ] {
        let error = LabelPools::of(&declared(&json!({
            "session": { "pool": { "sources": list } }
        })))
        .expect_err("multi-entry Label session.pool.sources with an exempt source must be refused");

        let data = error.details().unwrap();
        assert_eq!(
            (error.code(), data["key"].clone(), data["layer"].clone()),
            (
                SETTING_INVALID.name,
                json!("session.pool.sources"),
                json!("run")
            ),
            "{}\n{data:?}",
            error.message()
        );
    }

    let pools = LabelPools::of(&declared(&json!({
        "session": {
            "pool": {
                "sources": [{
                    "kind": "profile_directory",
                    "path": "/tmp/profile",
                    "browser": "chrome",
                    "domains": ["example.com"],
                }]
            }
        }
    })))
    .expect("single-entry exempt Label session.pool.sources remains valid");
    assert!(
        pools
            .exempt_pools(None)
            .contains(&PoolKey::Label("account".to_owned()))
    );
}

/// Covers: `story:6-254`
#[test]
fn exempt_pools_marks_profile_directory_and_borrowed_browser_pools_only() {
    use std::collections::BTreeSet;

    use goodfetch_protocol::settings::session_source::{BrowserName, SessionSource};

    let labels = BTreeMap::from([
        (
            "profile".to_owned(),
            LabelDeclaration {
                settings: serde_json::from_value(json!({
                    "session": {
                        "source": {
                            "kind": "profile_directory",
                            "path": "/tmp/profile",
                            "browser": "chromium",
                            "domains": ["example.com"],
                        }
                    }
                }))
                .unwrap(),
                ..LabelDeclaration::default()
            },
        ),
        (
            "borrowed".to_owned(),
            LabelDeclaration {
                settings: serde_json::from_value(json!({
                    "session": {
                        "source": {
                            "kind": "cdp_url",
                            "url": "ws://127.0.0.1:9222/devtools/browser/1",
                        }
                    }
                }))
                .unwrap(),
                ..LabelDeclaration::default()
            },
        ),
        (
            "fresh".to_owned(),
            LabelDeclaration {
                settings: serde_json::from_value(json!({
                    "session": { "source": null }
                }))
                .unwrap(),
                ..LabelDeclaration::default()
            },
        ),
        (
            "saved".to_owned(),
            LabelDeclaration {
                settings: serde_json::from_value(json!({
                    "session": {
                        "source": { "kind": "saved_identity", "name": "alice" }
                    }
                }))
                .unwrap(),
                ..LabelDeclaration::default()
            },
        ),
    ]);

    let pools = LabelPools::of(&labels).unwrap();
    let run_running = SessionSource::RunningBrowser {
        browser: BrowserName::Chrome,
        domains: vec!["example.com".to_owned()],
        path: None,
    };
    assert_eq!(
        pools.exempt_pools(Some(&run_running)),
        BTreeSet::from([
            PoolKey::Run,
            PoolKey::Label("profile".to_owned()),
            PoolKey::Label("borrowed".to_owned()),
        ])
    );
    assert_eq!(
        pools.exempt_pools(None),
        BTreeSet::from([
            PoolKey::Label("profile".to_owned()),
            PoolKey::Label("borrowed".to_owned()),
        ])
    );
}

/// A Label that gets its own pool solely for `secrets.*` or
/// `session.http_credentials` without setting `session.source` or
/// `session.pool.sources` inherits the Run's source / pool sources,
/// exemption, and Saved-identity proxy pinning; an explicit `session.source:
/// null` clears all three (B3, B1).
///
/// Covers: `story:8-236`, `setting:session.source`, `setting:session.pool.sources`
#[test]
fn label_own_pool_without_source_inherits_run_source_exemption_and_saved_identity() {
    use std::collections::BTreeSet;

    use goodfetch_protocol::settings::session_source::{BrowserName, SessionSource};

    let labels = BTreeMap::from([
        (
            "secret_only".to_owned(),
            LabelDeclaration {
                settings: serde_json::from_value(json!({
                    "secrets": {
                        "placeholders": {
                            "api": { "reference": "env:API", "domains": ["example.com"] }
                        }
                    }
                }))
                .unwrap(),
                ..LabelDeclaration::default()
            },
        ),
        (
            "creds_only".to_owned(),
            LabelDeclaration {
                settings: serde_json::from_value(json!({
                    "session": {
                        "http_credentials": [{
                            "domains": ["example.com"],
                            "username": "u",
                            "password": "env:P"
                        }]
                    }
                }))
                .unwrap(),
                ..LabelDeclaration::default()
            },
        ),
        (
            "explicit_fresh".to_owned(),
            LabelDeclaration {
                settings: serde_json::from_value(json!({
                    "session": { "source": null }
                }))
                .unwrap(),
                ..LabelDeclaration::default()
            },
        ),
    ]);

    let alice = SessionSource::SavedIdentity {
        name: "alice".to_owned(),
    };
    let bob = SessionSource::SavedIdentity {
        name: "bob".to_owned(),
    };
    let secret_key = PoolKey::Label("secret_only".to_owned());
    let creds_key = PoolKey::Label("creds_only".to_owned());
    let fresh_key = PoolKey::Label("explicit_fresh".to_owned());

    // Without Run pool sources: inheriting Labels return `None` (inherit Run's
    // `session.source`), while explicit `null` returns `Some(None)`.
    let pools = LabelPools::of(&labels).unwrap();
    assert_eq!(pools.source_at(&secret_key, Some(0)), None);
    assert_eq!(pools.source_at(&creds_key, Some(0)), None);
    assert_eq!(pools.source_at(&fresh_key, Some(0)), Some(None));
    assert!(pools.inherits_run_source(&secret_key));
    assert!(pools.inherits_run_source(&creds_key));
    assert!(!pools.inherits_run_source(&fresh_key));
    assert_eq!(
        pools.saved_identity_pools(Some(&alice)),
        BTreeSet::from([PoolKey::Run, secret_key.clone(), creds_key.clone()])
    );
    let run_running = SessionSource::RunningBrowser {
        browser: BrowserName::Chrome,
        domains: vec!["example.com".to_owned()],
        path: None,
    };
    assert_eq!(
        pools.exempt_pools(Some(&run_running)),
        BTreeSet::from([PoolKey::Run, secret_key.clone(), creds_key.clone()])
    );

    // With Run `session.pool.sources`: inheriting Labels rotate through Run's list.
    let with_sources = pools.with_run_sources(vec![alice.clone(), bob.clone()]);
    assert_eq!(
        with_sources.source_at(&secret_key, Some(0)),
        Some(Some(alice.clone()))
    );
    assert_eq!(
        with_sources.source_at(&secret_key, Some(1)),
        Some(Some(bob))
    );
    assert_eq!(with_sources.source_at(&fresh_key, Some(0)), Some(None));
    assert!(with_sources.uses_run_pool_sources(&secret_key));
    assert!(!with_sources.uses_run_pool_sources(&fresh_key));
    assert_eq!(
        with_sources.saved_identity_pools(None),
        BTreeSet::from([PoolKey::Run, secret_key, creds_key])
    );
}
