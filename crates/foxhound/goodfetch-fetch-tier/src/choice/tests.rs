//! Covers: `story:5-115`, `story:5-118`

use std::collections::BTreeMap;

use goodfetch_engine::settings::{Layers, Values, resolve};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::entries::MODULES;
use goodfetch_protocol::foxhound::crawl::LabelDeclaration;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::setting_scopes;
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_protocol::settings::page_check::PageCheck;
use serde_json::{Map, Value, json};

use super::{
    Choosing, Forced, HttpFrom, LabelSettings, RunTier, TierChoice, Unserved, undeclared, unserved,
};

/// The Labels named in `labels`, each declared with its nested settings.
fn declared(labels: &[(&str, Value)]) -> BTreeMap<String, LabelDeclaration> {
    labels
        .iter()
        .map(|(name, settings)| {
            (
                (*name).to_owned(),
                LabelDeclaration {
                    payload: None,
                    settings: settings.as_object().cloned().unwrap_or_default(),
                },
            )
        })
        .collect()
}

fn forcing(tier: FetchTier, label: Option<&str>) -> Choosing {
    Choosing::Forced(forced(tier, label))
}

fn forced(tier: FetchTier, label: Option<&str>) -> TierChoice {
    TierChoice {
        tier,
        forced: Some(Forced {
            label: label.map(str::to_owned),
            strict_http: false,
        }),
    }
}

/// A Label's own `fetch.tier` forces its requests only, over the Run's;
/// `auto`, set for a Label or the Run or the Run's built-in default, leaves
/// the tier to the engine's choice.
#[rstest::rstest]
#[case::label_forces_its_own(
    "list",
    RunTier::Forced(FetchTier::Browser),
    forcing(FetchTier::Http, Some("list"))
)]
#[case::another_label_takes_the_runs(
    "page",
    RunTier::Forced(FetchTier::Browser),
    forcing(FetchTier::Browser, None)
)]
#[case::an_auto_the_run_set("page", RunTier::Auto, Choosing::Engine)]
#[case::an_auto_the_label_set_under_a_forced_run(
    "auto",
    RunTier::Forced(FetchTier::Browser),
    Choosing::Engine
)]
#[case::an_auto_the_label_set_under_the_default("auto", RunTier::Auto, Choosing::Engine)]
#[case::the_default_is_the_engines_choice("page", RunTier::Auto, Choosing::Engine)]
#[case::undeclared_under_the_default("other", RunTier::Auto, Choosing::Engine)]
#[case::undeclared_under_a_forced_run(
    "other",
    RunTier::Forced(FetchTier::Http),
    forcing(FetchTier::Http, None)
)]
#[case::undeclared_under_an_auto_the_run_set("other", RunTier::Auto, Choosing::Engine)]
fn a_labels_tier_forces_its_own_requests_over_the_runs(
    #[case] label: &str,
    #[case] run: RunTier,
    #[case] expected: Choosing,
) {
    let tiers = LabelSettings::of(&declared(&[
        ("list", json!({ "fetch": { "tier": "http" } })),
        ("page", json!({})),
        (
            "auto",
            json!({ "fetch": { "tier": "auto", "encoding": "shift_jis" } }),
        ),
    ]))
    .unwrap();

    assert_eq!(tiers.choose(label, run), expected);
}

/// A Label key other than `fetch.tier`, `fetch.encoding`,
/// `session.page_check` and `session.source` is refused with `setting_not_applicable`,
/// `fetch.tier_race` among them since it is set for the Run only; a
/// `fetch.tier` naming no tier, a `fetch.encoding` that is no WHATWG
/// Encoding label, and a `session.page_check` that is no Page check, with
/// `setting_invalid`, each naming the key.
#[rstest::rstest]
#[case::other_key(json!({ "timeout": { "handler": 5000 } }), "setting_not_applicable", "timeout.handler")]
#[case::unknown_tier(json!({ "fetch": { "tier": "fast" } }), "setting_invalid", "fetch.tier")]
#[case::not_text(json!({ "fetch": { "tier": 3 } }), "setting_invalid", "fetch.tier")]
#[case::a_race(json!({ "fetch": { "tier_race": true } }), "setting_not_applicable", "fetch.tier_race")]
#[case::unknown_encoding(json!({ "fetch": { "encoding": "klingon" } }), "setting_invalid", "fetch.encoding")]
#[case::encoding_not_text(json!({ "fetch": { "encoding": 8 } }), "setting_invalid", "fetch.encoding")]
#[case::unknown_extractor(json!({ "content": { "extractor": "readability" } }), "setting_invalid", "content.extractor")]
#[case::unknown_sender(json!({ "fetch": { "http_from": "proxy" } }), "setting_invalid", "fetch.http_from")]
#[case::sender_not_text(json!({ "fetch": { "http_from": true } }), "setting_invalid", "fetch.http_from")]
/// Covers: `story:5-137`, `setting:session.page_check`
#[case::no_page_check(
    json!({ "session": { "page_check": { "expected_page": { "kind": "css" } } } }),
    "setting_invalid",
    "session.page_check"
)]
#[case::another_session_key(
    json!({ "session": { "pool": { "max_size": 2 } } }),
    "setting_not_applicable",
    "session.pool.max_size"
)]
/// Covers: `setting:browser.access_mode`
#[case::an_access_mode(json!({ "browser": { "access_mode": "stealth" } }), "setting_not_applicable", "browser.access_mode")]
/// Covers: `setting:stealth.fingerprint_method`
#[case::a_stealth_item(json!({ "stealth": { "fingerprint_method": "engine" } }), "setting_not_applicable", "stealth.fingerprint_method")]
#[case::a_hook_timeout_not_a_duration(json!({ "timeout": { "hook": "fast" } }), "setting_invalid", "timeout.hook")]
#[case::a_retry_not_a_boolean(json!({ "crawl": { "retry": { "handler_failed": "yes" } } }), "setting_invalid", "crawl.retry.handler_failed")]
#[case::a_secret_placeholder_raw_value(
    json!({ "secrets": { "placeholders": { "api": { "reference": "raw-secret-not-a-ref", "domains": ["example.com"] } } } }),
    "setting_invalid",
    "secrets.placeholders"
)]
#[case::a_secret_placeholder_subdomain(
    json!({ "secrets": { "placeholders": { "api": { "reference": "env:API", "domains": ["www.example.com"] } } } }),
    "setting_invalid",
    "secrets.placeholders"
)]
fn a_label_setting_it_cannot_take_is_refused(
    #[case] settings: Value,
    #[case] code: &str,
    #[case] key: &str,
) {
    let error = LabelSettings::of(&declared(&[("list", settings)])).unwrap_err();

    assert_eq!(
        (
            error.code(),
            error.details().and_then(|details| details["key"].as_str())
        ),
        (code, Some(key))
    );
}

/// A Label setting any Run identity-policy key (`proxy.*`,
/// `browser.access_mode`, `stealth.*`, or `identified.*`) is refused with
/// `setting_not_applicable`, naming the key and explaining that one crawl
/// presents one identity policy across every Session of its pools
/// (ADRs 0093 and 0117; #1194).
#[rstest::rstest]
#[case::proxy_null(json!({ "proxy": null }), "proxy")]
#[case::proxy_kind(json!({ "proxy": { "kind": "isp" } }), "proxy.kind")]
#[case::access_mode(json!({ "browser": { "access_mode": "stealth" } }), "browser.access_mode")]
#[case::stealth_null(json!({ "stealth": null }), "stealth")]
#[case::fingerprint_method(json!({ "stealth": { "fingerprint_method": "basic" } }), "stealth.fingerprint_method")]
#[case::generated_identity(json!({ "stealth": { "generated_identity": false } }), "stealth.generated_identity")]
#[case::identity_os(json!({ "stealth": { "identity": { "os": ["windows"] } } }), "stealth.identity.os")]
#[case::identity_device(json!({ "stealth": { "identity": { "device": ["desktop"] } } }), "stealth.identity.device")]
#[case::identity_brand(json!({ "stealth": { "identity": { "brand": ["edge"] } } }), "stealth.identity.brand")]
#[case::human_input(json!({ "stealth": { "human_input": false } }), "stealth.human_input")]
#[case::allow_runtime(json!({ "stealth": { "allow_runtime": true } }), "stealth.allow_runtime")]
#[case::chromium_build(json!({ "stealth": { "chromium_build": "goodfetch" } }), "stealth.chromium_build")]
#[case::identified_null(json!({ "identified": null }), "identified")]
#[case::signing_key(json!({ "identified": { "signing_key": "env:BOT_KEY" } }), "identified.signing_key")]
#[case::signature_agent(json!({ "identified": { "signature_agent": "https://bot.example" } }), "identified.signature_agent")]
#[case::signature_profile(json!({ "identified": { "signature_profile": "cloudflare" } }), "identified.signature_profile")]
fn a_label_setting_an_identity_policy_key_names_the_run_policy_in_its_refusal(
    #[case] settings: Value,
    #[case] key: &str,
) {
    let error = LabelSettings::of(&declared(&[("account", settings)])).unwrap_err();
    let details = error.details().expect("setting_not_applicable details");

    assert_eq!(
        (
            error.code(),
            details["key"].as_str(),
            details["layer"].as_str(),
            error.message().contains("which a Label never takes"),
            error.message().contains("one identity policy"),
            error.message().contains("does not take in this engine"),
        ),
        (
            "setting_not_applicable",
            Some(key),
            Some("run"),
            true,
            true,
            false
        ),
        "unexpected refusal message for {key}: {}",
        error.message()
    );
}

/// A non-array object on a Label's `session.pool.sources` (such as
/// `{ "bad": 1 }`) is kept whole by `LabelSettings::of` so `LabelPools::of`
/// refuses it with `setting_invalid` instead of `LabelSettings::of` flattening
/// it into `setting_not_applicable` on `session.pool.sources.bad`.
#[test]
fn a_non_array_object_on_label_session_pool_sources_passes_label_settings() {
    LabelSettings::of(&declared(&[(
        "account",
        json!({ "session": { "pool": { "sources": { "bad": 1 } } } }),
    )]))
    .expect("LabelPools::of owns validating session.pool.sources shape");
}

/// A Label is refused exactly the settings the scope rule does not give a
/// Label (ADR 0093), each with `setting_not_applicable`; one it gives is at
/// most `setting_invalid` for a `null` it cannot take.
#[test]
fn a_label_takes_exactly_the_settings_whose_scopes_include_a_label() {
    for setting in MODULES.iter().flat_map(|entries| entries.settings.iter()) {
        let nested = setting
            .name
            .rsplit('.')
            .fold(Value::Null, |inner, segment| {
                Value::Object(Map::from_iter([(segment.to_owned(), inner)]))
            });

        let refused = LabelSettings::of(&declared(&[("list", nested)]))
            .err()
            .is_some_and(|error| error.code() == "setting_not_applicable");

        assert_eq!(
            refused,
            !setting_scopes::label_sets(setting.name),
            "{}",
            setting.name
        );
    }
}

/// A Label sets `timeout.hook` and `crawl.retry.handler_failed` for its
/// own requests' Hooks and handler (ADR 0104); a Label that sets neither
/// leaves both to the Run.
#[test]
fn a_label_sets_its_own_hook_deadline_and_handler_retry() {
    let settings = LabelSettings::of(&declared(&[
        (
            "detail",
            json!({ "timeout": { "hook": 250 }, "crawl": { "retry": { "handler_failed": true } } }),
        ),
        ("list", json!({})),
    ]))
    .unwrap();

    assert_eq!(
        (
            settings.hook_timeouts().collect::<Vec<_>>(),
            settings.retries_handler_failed("detail"),
            settings.retries_handler_failed("list"),
        ),
        (vec![("detail", 250)], Some(true), None)
    );
}

/// The encoding `fetch.encoding` forces on a request's own document: its
/// Label's, else the Run's, each a WHATWG Encoding label as WHATWG maps
/// it, else none.
///
/// Covers: `story:5-129`, `setting:fetch.encoding`
#[rstest::rstest]
#[case::the_labels_own("list", Some("utf-8"), Some(encoding_rs::SHIFT_JIS))]
#[case::the_runs_for_a_label_setting_none("page", Some("latin1"), Some(encoding_rs::WINDOWS_1252))]
#[case::the_runs_for_an_undeclared_label("other", Some("shift_jis"), Some(encoding_rs::SHIFT_JIS))]
#[case::none("page", None, None)]
fn a_requests_forced_encoding_is_its_labels_else_the_runs(
    #[case] label: &str,
    #[case] run: Option<&str>,
    #[case] expected: Option<&'static encoding_rs::Encoding>,
) {
    let tiers = LabelSettings::of(&declared(&[
        ("list", json!({ "fetch": { "encoding": "Shift_JIS" } })),
        ("page", json!({ "fetch": { "encoding": null } })),
    ]))
    .unwrap();

    assert_eq!(tiers.encoding(label, run), expected);
}

/// Where a request's HTTP leaves from under `auto`: its Label's
/// `fetch.http_from`, else the Run's; a Label that sets it is accepted
/// beside its `fetch.tier`, which it leaves alone.
///
/// Covers: `setting:fetch.http_from`
#[rstest::rstest]
#[case::the_labels_own("api", HttpFrom::Browser, HttpFrom::Transport)]
#[case::the_labels_learned("learning", HttpFrom::Transport, HttpFrom::Learned)]
#[case::the_runs_for_a_label_setting_none("page", HttpFrom::Transport, HttpFrom::Transport)]
#[case::the_runs_for_an_undeclared_label("other", HttpFrom::Learned, HttpFrom::Learned)]
#[case::the_default("page", HttpFrom::default(), HttpFrom::Learned)]
fn a_requests_http_leaves_from_its_labels_choice_else_the_runs(
    #[case] label: &str,
    #[case] run: HttpFrom,
    #[case] expected: HttpFrom,
) {
    let labels = LabelSettings::of(&declared(&[
        (
            "api",
            json!({ "fetch": { "http_from": "transport", "tier": "auto" } }),
        ),
        ("learning", json!({ "fetch": { "http_from": "learned" } })),
        ("page", json!({})),
    ]))
    .unwrap();

    assert_eq!(
        (
            labels.http_from(label, run),
            labels.choose("api", RunTier::Auto)
        ),
        (expected, Choosing::Engine)
    );
}

/// A Label accepts `crawl.trap_links.avoid` as a Boolean and refuses a
/// non-Boolean with `setting_invalid`.
///
/// Covers: `setting:crawl.trap_links.avoid`
#[test]
fn a_label_sets_crawl_trap_links_avoid_as_a_boolean() {
    let labels = LabelSettings::of(&declared(&[
        (
            "traps",
            json!({ "crawl": { "trap_links": { "avoid": false } } }),
        ),
        (
            "strict",
            json!({ "crawl": { "trap_links": { "avoid": true } } }),
        ),
        ("plain", json!({})),
    ]))
    .unwrap();
    let entries: Vec<(&str, bool)> = labels.avoid_trap_links().collect();
    assert_eq!(entries, vec![("strict", true), ("traps", false)]);

    let error = LabelSettings::of(&declared(&[(
        "bad",
        json!({ "crawl": { "trap_links": { "avoid": "off" } } }),
    )]))
    .unwrap_err();
    assert_eq!(error.code(), "setting_invalid");
}

/// The Run's `fetch.http_from` under `run`, its Run layer, and whether the
/// Run's settings weaken it.
fn run_http_from(run: Value) -> (HttpFrom, bool) {
    let Value::Object(run) = run else {
        panic!("settings are a table");
    };
    let layers = Layers {
        run: Values::read(SettingsLayer::Run, &run, Product::Foxhound).unwrap(),
        ..Layers::default()
    };
    let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap();
    let weakened = resolved
        .weakened()
        .iter()
        .any(|weakened| weakened.key == "fetch.http_from");
    (HttpFrom::of_run(&resolved), weakened)
}

/// A Run that sets nothing learns per Label where its HTTP leaves from,
/// the ladder (issue 3106), and a default is not a weakening: only
/// `transport` is named in `weakened` (ADR 0023's note of 2026-11-21).
///
/// Covers: `setting:fetch.http_from`
#[rstest::rstest]
#[case::by_default(json!({}), (HttpFrom::Learned, false))]
#[case::learned(json!({ "fetch": { "http_from": "learned" } }), (HttpFrom::Learned, false))]
#[case::browser(json!({ "fetch": { "http_from": "browser" } }), (HttpFrom::Browser, false))]
#[case::transport(json!({ "fetch": { "http_from": "transport" } }), (HttpFrom::Transport, true))]
fn fetch_http_from_defaults_to_learned_and_weakens_only_under_transport(
    #[case] run: Value,
    #[case] expected: (HttpFrom, bool),
) {
    assert_eq!(run_http_from(run), expected);
}

/// A Label's own `session.page_check` is read whole beside its
/// `fetch.tier`; a Label setting none has none of its own.
///
/// Covers: `story:5-137`, `setting:session.page_check`
#[test]
fn a_labels_page_check_is_read_whole() {
    let check = json!({
        "login_page": { "kind": "glob", "pattern": "**/login" },
        "expected_page": { "kind": "css", "selector": "#app h1" },
    });
    let labels = LabelSettings::of(&declared(&[
        (
            "app",
            json!({ "fetch": { "tier": "http" }, "session": { "page_check": check } }),
        ),
        ("page", json!({})),
    ]))
    .unwrap();

    assert_eq!(
        (
            labels.page_check("app"),
            labels.page_check("page"),
            labels.page_check("other"),
            labels.choose("app", RunTier::Auto),
        ),
        (
            Some(&serde_json::from_value::<PageCheck>(check).unwrap()),
            None,
            None,
            forcing(FetchTier::Http, Some("app")),
        )
    );
}

/// A Label's `session.source`, which the Session pool reads, is taken
/// beside its `fetch.tier`, whatever its shape, and changes no tier.
///
/// Covers: `story:5-136`
#[rstest::rstest]
#[case::fresh(json!({ "session": { "source": null }, "fetch": { "tier": "browser" } }))]
#[case::a_source(json!({
    "session": { "source": { "kind": "cdp_url", "url": "http://127.0.0.1:9222" } },
    "fetch": { "tier": "browser" },
}))]
fn a_labels_session_source_is_taken_beside_its_tier(#[case] settings: Value) {
    let tiers = LabelSettings::of(&declared(&[("account", settings)])).unwrap();

    assert_eq!(
        tiers.choose("account", RunTier::Auto),
        forcing(FetchTier::Browser, Some("account"))
    );
}

/// Under `auto` a call the tier cannot serve ends the attempt with
/// `attempt_ended` naming the escalation; under a forced tier it fails
/// with `browser_required` naming `fetch.tier`, the tier, the Label and
/// the call, and for a wait also the content the page may lack.
#[test]
fn an_unserved_call_escalates_under_auto_and_is_refused_under_a_forced_tier() {
    let auto = TierChoice {
        tier: FetchTier::Http,
        forced: None,
    };
    let by_label = forced(FetchTier::Http, Some("list"));

    let Unserved::Escalated(escalated) = unserved(&auto, "locator.click", false) else {
        panic!("an unserved call under `auto` escalates");
    };
    let Unserved::Refused(refused) = unserved(&by_label, "locator.wait_for", true) else {
        panic!("an unserved call under a forced tier is refused");
    };

    assert_eq!(
        (
            escalated.code(),
            escalated.details().cloned().map(Value::Object),
            refused.code(),
            refused.details().cloned().map(Value::Object),
        ),
        (
            "attempt_ended",
            Some(json!({ "reason": "escalated", "call": "locator.click", "tier": "http" })),
            "browser_required",
            Some(json!({
                "key": "fetch.tier",
                "tier": "http",
                "label": "list",
                "call": "locator.wait_for",
                "fix": "`fetch.tier: auto` or `fetch.tier: browser`, or the page may simply lack what it waits for",
            })),
        )
    );
}

/// A request's own document that only a guess could decode fails under a
/// forced tier with `browser_required`, its call `fetch.encoding` and its
/// fix naming `fetch.encoding` and `fetch.tier` (ADR 0119, G6).
///
/// Covers: `story:5-129`, `error:browser_required`
#[test]
fn an_undeclared_document_under_a_forced_tier_names_fetch_encoding_and_fetch_tier() {
    let error = undeclared(
        FetchTier::Http,
        &Forced {
            label: Some("list".to_owned()),
            strict_http: false,
        },
        "https://shop.test/a",
    );

    let mut details = error.details().cloned().unwrap_or_default();
    let fix = details.remove("fix").unwrap_or_default();
    assert_eq!(
        (
            error.code(),
            Value::Object(details),
            [
                "`fetch.encoding`",
                "`fetch.tier: auto`",
                "`fetch.tier: browser`"
            ]
            .map(|named| fix.as_str().is_some_and(|fix| fix.contains(named))),
            error.message().contains("https://shop.test/a"),
        ),
        (
            "browser_required",
            json!({
                "key": "fetch.tier",
                "tier": "http",
                "label": "list",
                "call": "fetch.encoding",
            }),
            [true; 3],
            true,
        )
    );
}

/// Under `RunTier::StrictHttp`, every Label resolves to forced `http` with
/// `strict_http: true`, and both `unserved` and `undeclared` report
/// `browser_required` naming `fetch.strict_http` (Spec #4754 / #4850).
#[test]
fn strict_http_forces_http_across_scopes_and_names_fetch_strict_http_on_refusal() {
    let tiers = LabelSettings::of(&declared(&[
        ("list", json!({ "fetch": { "tier": "http" } })),
        ("auto", json!({ "fetch": { "tier": "auto" } })),
        ("page", json!({})),
    ]))
    .unwrap();

    assert_eq!(
        tiers.choose("list", RunTier::StrictHttp),
        Choosing::Forced(TierChoice {
            tier: FetchTier::Http,
            forced: Some(Forced {
                label: Some("list".to_owned()),
                strict_http: true,
            }),
        })
    );
    assert_eq!(
        tiers.choose("auto", RunTier::StrictHttp),
        Choosing::Forced(TierChoice {
            tier: FetchTier::Http,
            forced: Some(Forced {
                label: None,
                strict_http: true,
            }),
        })
    );
    assert_eq!(
        tiers.choose("page", RunTier::StrictHttp),
        Choosing::Forced(TierChoice {
            tier: FetchTier::Http,
            forced: Some(Forced {
                label: None,
                strict_http: true,
            }),
        })
    );
    // Defense in depth: even if a Label forced a non-HTTP tier (e.g. from a
    // persisted run file), `RunTier::StrictHttp` must never return non-HTTP.
    let browser_tiers = LabelSettings::of(&declared(&[(
        "browser_label",
        json!({ "fetch": { "tier": "browser" } }),
    )]))
    .unwrap();
    assert_eq!(
        browser_tiers.choose("browser_label", RunTier::StrictHttp),
        Choosing::Forced(TierChoice {
            tier: FetchTier::Http,
            forced: Some(Forced {
                label: None,
                strict_http: true,
            }),
        })
    );

    let strict_choice = TierChoice {
        tier: FetchTier::Http,
        forced: Some(Forced {
            label: None,
            strict_http: true,
        }),
    };
    let Unserved::Refused(call_error) = unserved(&strict_choice, "page.evaluate", false) else {
        panic!("strict_http must refuse browser-only calls instead of escalating");
    };
    let call_details = call_error.details().cloned().unwrap_or_default();
    assert_eq!(call_error.code(), "browser_required");
    assert_eq!(call_details["key"], "fetch.strict_http");
    assert_eq!(call_details["call"], "page.evaluate");

    let enc_error = undeclared(
        FetchTier::Http,
        strict_choice.forced.as_ref().unwrap(),
        "https://shop.test/shift-jis",
    );
    let enc_details = enc_error.details().cloned().unwrap_or_default();
    assert_eq!(enc_error.code(), "browser_required");
    assert_eq!(enc_details["key"], "fetch.strict_http");
    assert_eq!(enc_details["call"], "fetch.encoding");
}

/// Nearest-scope resolution for `secrets.placeholders` (ADRs 0092 and 0093):
/// a Label's binding wins over the Run's while preserving sibling Run
/// bindings, and a Session's binding wins over the Label's.
#[test]
fn secret_placeholder_bindings_resolve_nearest_scope_session_over_label_over_run() {
    use goodfetch_protocol::secrets::placeholders::SECRETS_PLACEHOLDERS;

    let run_map = json!({
        "secrets": {
            "placeholders": {
                "api_token": { "reference": "env:RUN_TOKEN", "domains": ["example.com"] },
                "run_only": { "reference": "env:RUN_ONLY", "domains": ["example.com"] },
            }
        }
    })
    .as_object()
    .cloned()
    .unwrap();
    let run_resolved = resolve(
        &Layers {
            run: Values::read(SettingsLayer::Run, &run_map, Product::Foxhound).unwrap(),
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();

    let labels = LabelSettings::of(&declared(&[
        (
            "account",
            json!({
                "secrets": {
                    "placeholders": {
                        "api_token": { "reference": "env:LABEL_TOKEN", "domains": ["example.com"] },
                    }
                }
            }),
        ),
        ("anonymous", json!({})),
    ]))
    .unwrap();

    // Anonymous Label inherits the Run's bindings unchanged.
    let anon_resolved = run_resolved
        .beneath(&labels.session_values("anonymous"))
        .unwrap();
    assert_eq!(
        anon_resolved.value(&SECRETS_PLACEHOLDERS)["api_token"]["reference"],
        json!("env:RUN_TOKEN")
    );
    assert_eq!(
        anon_resolved.value(&SECRETS_PLACEHOLDERS)["run_only"]["reference"],
        json!("env:RUN_ONLY")
    );

    // Account Label overrides `api_token` while keeping the Run's `run_only`.
    let label_resolved = run_resolved
        .beneath(&labels.session_values("account"))
        .unwrap();
    assert_eq!(
        label_resolved.value(&SECRETS_PLACEHOLDERS)["api_token"]["reference"],
        json!("env:LABEL_TOKEN")
    );
    assert_eq!(
        label_resolved.value(&SECRETS_PLACEHOLDERS)["run_only"]["reference"],
        json!("env:RUN_ONLY")
    );

    // Session scope overrides the Label's `api_token` while keeping `run_only`.
    let session_map = json!({
        "secrets": {
            "placeholders": {
                "api_token": { "reference": "env:SESSION_TOKEN", "domains": ["example.com"] },
            }
        }
    })
    .as_object()
    .cloned()
    .unwrap();
    let session_values = Values::read(SettingsLayer::Run, &session_map, Product::Foxhound).unwrap();
    let session_resolved = label_resolved.beneath(&session_values).unwrap();
    assert_eq!(
        session_resolved.value(&SECRETS_PLACEHOLDERS)["api_token"]["reference"],
        json!("env:SESSION_TOKEN")
    );
    assert_eq!(
        session_resolved.value(&SECRETS_PLACEHOLDERS)["run_only"]["reference"],
        json!("env:RUN_ONLY")
    );
}

/// Invalid Label `session.http_credentials` values (raw password, subdomain
/// below its registrable domain, non-list string/object, or malformed list
/// entry) fail with `setting_invalid` naming `session.http_credentials` and
/// never quote any raw secret value in the error message or details (ADR 0092).
#[rstest::rstest]
#[case::raw_password(
    json!({
        "session": {
            "http_credentials": [{
                "username": "alice",
                "password": "SUPER_SECRET_RAW_PASSWORD",
                "domains": ["example.com"],
            }]
        }
    }),
    "SUPER_SECRET_RAW_PASSWORD"
)]
#[case::subdomain(
    json!({
        "session": {
            "http_credentials": [{
                "username": "alice",
                "password": "env:SITE_PASSWORD",
                "domains": ["www.example.com"],
            }]
        }
    }),
    "SITE_PASSWORD"
)]
#[case::non_list_string(
    json!({ "session": { "http_credentials": "SUPER_SECRET_NON_LIST" } }),
    "SUPER_SECRET_NON_LIST"
)]
#[case::non_list_object(
    json!({ "session": { "http_credentials": { "username": "alice", "password": "SUPER_SECRET_OBJ_PASSWORD", "domains": ["example.com"] } } }),
    "SUPER_SECRET_OBJ_PASSWORD"
)]
#[case::non_object_entry(
    json!({ "session": { "http_credentials": ["SUPER_SECRET_ARRAY_ELEM"] } }),
    "SUPER_SECRET_ARRAY_ELEM"
)]
fn label_http_credentials_refuses_invalid_values_without_quoting_raw_secrets(
    #[case] settings: Value,
    #[case] forbidden_fragment: &str,
) {
    let error = LabelSettings::of(&declared(&[("account", settings)])).unwrap_err();
    let details_json = error
        .details()
        .map(|details| Value::Object(details.clone()).to_string())
        .unwrap_or_default();

    assert_eq!(
        (
            error.code(),
            error.details().and_then(|details| details["key"].as_str()),
            error.message().contains(forbidden_fragment),
            details_json.contains(forbidden_fragment),
        ),
        (
            "setting_invalid",
            Some("session.http_credentials"),
            false,
            false,
        ),
        "unexpected error: message={} details={details_json}",
        error.message()
    );
}

/// Nearest-scope resolution for `session.http_credentials` (ADRs 0092 and
/// 0093): a valid Label entry is accepted, layers over the Run's
/// credentials, is overridden by a Session's credentials (`Session > Label >
/// Run`), and is emitted alongside `secrets.placeholders` in
/// `labels_with_session_values`.
#[test]
fn label_http_credentials_resolve_nearest_scope_session_over_label_over_run() {
    use goodfetch_protocol::secrets::placeholders::SECRETS_PLACEHOLDERS;
    use goodfetch_protocol::settings::SESSION_HTTP_CREDENTIALS;

    let run_creds = json!([{
        "username": "run-user",
        "password": "env:RUN_HTTP_PASS",
        "domains": ["example.com"],
    }]);
    let label_creds = json!([{
        "username": "label-user",
        "password": "env:LABEL_HTTP_PASS",
        "domains": ["example.com"],
    }]);
    let session_creds = json!([{
        "username": "session-user",
        "password": "env:SESSION_HTTP_PASS",
        "domains": ["example.com"],
    }]);

    let run_map = json!({
        "session": { "http_credentials": run_creds }
    })
    .as_object()
    .cloned()
    .unwrap();
    let run_resolved = resolve(
        &Layers {
            run: Values::read(SettingsLayer::Run, &run_map, Product::Foxhound).unwrap(),
            ..Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap();

    let labels = LabelSettings::of(&declared(&[
        (
            "account",
            json!({ "session": { "http_credentials": label_creds } }),
        ),
        (
            "both",
            json!({
                "session": { "http_credentials": label_creds },
                "secrets": {
                    "placeholders": {
                        "api_token": { "reference": "env:BOTH_TOKEN", "domains": ["example.com"] },
                    }
                }
            }),
        ),
        ("anonymous", json!({})),
    ]))
    .unwrap();

    let exported: Vec<&str> = labels
        .labels_with_session_values()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(exported, vec!["account", "both"]);

    // Anonymous Label inherits the Run's credentials unchanged.
    let anon_resolved = run_resolved
        .beneath(&labels.session_values("anonymous"))
        .unwrap();
    assert_eq!(anon_resolved.value(&SESSION_HTTP_CREDENTIALS), &run_creds);

    // Account Label overrides the Run's credentials.
    let label_resolved = run_resolved
        .beneath(&labels.session_values("account"))
        .unwrap();
    assert_eq!(
        label_resolved.value(&SESSION_HTTP_CREDENTIALS),
        &label_creds
    );

    // Combined Label emits both `session.http_credentials` and `secrets.placeholders`.
    let both_resolved = run_resolved
        .beneath(&labels.session_values("both"))
        .unwrap();
    assert_eq!(both_resolved.value(&SESSION_HTTP_CREDENTIALS), &label_creds);
    assert_eq!(
        both_resolved.value(&SECRETS_PLACEHOLDERS)["api_token"]["reference"],
        json!("env:BOTH_TOKEN")
    );

    // Session scope overrides the Label's credentials.
    let session_map = json!({
        "session": { "http_credentials": session_creds }
    })
    .as_object()
    .cloned()
    .unwrap();
    let session_values = Values::read(SettingsLayer::Run, &session_map, Product::Foxhound).unwrap();
    let session_resolved = label_resolved.beneath(&session_values).unwrap();
    assert_eq!(
        session_resolved.value(&SESSION_HTTP_CREDENTIALS),
        &session_creds
    );
}
