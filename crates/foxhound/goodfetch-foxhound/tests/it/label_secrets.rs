//! Label-scoped Secrets and per-Label Session pools on Foxhound's executable
//! against the Proving ground (ADRs 0067, 0092 and 0093; spec #565, ticket
//! #689):
//! - A Label declaring `secrets.placeholders` gets its own isolated Session
//!   pool (`<label>.session-*`), never sharing Sessions or cookies with an
//!   anonymous Label (`session-*`) or another account Label.
//! - Bindings resolve nearest scope first: Session > Label > Run, while
//!   inheriting sibling bindings from outer scopes.
//! - On both `http` and `browser` tiers, `page.request` with `secret_headers`
//!   resolves against the Label's bindings over the Run's and enforces bound
//!   domains on every hop.
//! - Label credentials appear in zero Datasets, Exports, Run traces, replies
//!   or logs (Secret canary search).
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test walking temporary export and trace files outside any async worker"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, Canaries, Output, Placement, ProvingGround, SecretKind, TestEnv,
    browser_cache, chrome_for_testing_files,
};
use serde_json::{Map, Value, json};

use crate::attached_with;
use crate::exports::{export, save_as};
use crate::fetch_tiers::{outcomes, requests_for};
use crate::frontier::crawl_from;

const SEED: u64 = 689;
const BOUND_DOMAIN: &str = "canaries.test";
const ENDPOINT_HOST: &str = "4.canaries.test";
const COOKIE_HOST: &str = "fetch-edge.test";
const ELSEWHERE_HOST: &str = "elsewhere.test";
const RUN_TOKEN_ENV: &str = "GF_TEST_689_RUN_TOKEN";
const RUN_ONLY_ENV: &str = "GF_TEST_689_RUN_ONLY";
const LABEL_TOKEN_ENV: &str = "GF_TEST_689_LABEL_TOKEN";
const OTHER_LABEL_TOKEN_ENV: &str = "GF_TEST_689_OTHER_LABEL_TOKEN";
const SESSION_TOKEN_ENV: &str = "GF_TEST_689_SESSION_TOKEN";

struct PlantedTokens {
    run_token: String,
    run_only: String,
    label_token: String,
    other_label_token: String,
    session_token: String,
}

impl PlantedTokens {
    fn plant(canaries: &mut Canaries, proving_ground: &ProvingGround) -> Self {
        let mut next = || {
            canaries
                .plant_through(proving_ground, SecretKind::HeaderValue)
                .unwrap()
                .value()
                .to_owned()
        };
        Self {
            run_token: next(),
            run_only: next(),
            label_token: next(),
            other_label_token: next(),
            session_token: next(),
        }
    }
}

fn crawl_settings(proving_ground: &ProvingGround, tier: &str) -> Value {
    let address = proving_ground.address().ip().to_string();
    let mut resolve: Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, addr)| (host.clone(), json!([addr])))
        .collect();
    resolve.insert(ELSEWHERE_HOST.to_owned(), json!([address]));
    let private_ranges: Vec<String> = resolve.keys().cloned().collect();
    json!({
        "network": { "resolve": resolve },
        "egress": { "private_ranges": private_ranges },
        "fetch": { "tier": tier },
        "session": { "pool": { "max_size": 1 } },
        "crawl": {
            "scope": { "strategy": "all" },
            "content_types": ["text/html", "application/json"],
            "handle_statuses": [401],
            "handler": { "concurrency": 1 },
        },
        "site_preferences": { "respect_robots_txt": false },
        "consent": { "handling": "off" },
        "secrets": {
            "placeholders": {
                "api_token": {
                    "reference": format!("env:{RUN_TOKEN_ENV}"),
                    "domains": [BOUND_DOMAIN],
                },
                "shared_token": {
                    "reference": format!("env:{RUN_ONLY_ENV}"),
                    "domains": [BOUND_DOMAIN],
                },
            }
        },
    })
}

fn bearer_header(placeholder: &str) -> Value {
    json!({
        "Authorization": {
            "form": "value",
            "placeholder": placeholder,
            "prefix": "Bearer ",
        }
    })
}

fn assert_no_canary_leaks(
    canaries: &Canaries,
    env: &TestEnv,
    excluded_dir: Option<&Path>,
    replies: &[Value],
    stderr: &str,
) {
    let replies_bytes = serde_json::to_vec(replies).unwrap();
    let files = crate::collect_files_excluding(env.folder(), excluded_dir);
    let mut outputs = vec![
        Output::Bytes {
            name: "replies",
            bytes: &replies_bytes,
        },
        Output::Bytes {
            name: "stderr",
            bytes: stderr.as_bytes(),
        },
    ];
    outputs.extend(files.iter().map(|path| Output::Path(path)));
    let leaks = canaries.leaks(&outputs).unwrap();
    assert!(leaks.is_empty(), "secret canary leaked: {leaks:?}");
}

fn session_override_request(
    inside: &mut crate::frontier::Inside<'_>,
    run_id: &str,
    session_url: &str,
    replies: &mut Vec<Value>,
) {
    let opened_session = inside.call(
        "run.new_session",
        &json!({
            "run_id": run_id,
            "settings": {
                "secrets": {
                    "placeholders": {
                        "api_token": {
                            "reference": format!("env:{SESSION_TOKEN_ENV}"),
                            "domains": [BOUND_DOMAIN],
                        }
                    }
                }
            }
        }),
    );
    replies.push(opened_session.clone());
    let session_id = opened_session["result"]["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("run.new_session failed: {opened_session}"))
        .to_owned();

    let opened_page = inside.call("session.new_page", &json!({ "session_id": session_id }));
    replies.push(opened_page.clone());
    let page_id = opened_page["result"]["page_id"]
        .as_str()
        .unwrap_or_else(|| panic!("session.new_page failed: {opened_page}"))
        .to_owned();

    let session_req = inside.call(
        "page.request",
        &json!({
            "page_id": page_id,
            "url": session_url,
            "secret_headers": bearer_header("api_token"),
        }),
    );
    replies.push(session_req.clone());
    assert_eq!(
        session_req["result"]["status"],
        json!(200),
        "Session-scoped api_token request must succeed: {session_req}"
    );

    let closed = inside.call("session.close", &json!({ "session_id": session_id }));
    replies.push(closed);
}

fn over_tls(proving_ground: &ProvingGround, host: &str, path: &str) -> String {
    proving_ground
        .url(host, path)
        .replacen("http://", "https://", 1)
}

/// A crawl with account Labels setting `secrets.placeholders` and an anonymous
/// Label keeps each Label's Session pool isolated (`account.session-1`,
/// `other_account.session-1`, `session-1`), keeps cookies isolated per pool on
/// both tiers, sends each Label's own credentials and none for the anonymous
/// Label (verified on the Proving ground's server-side record), resolves
/// bindings nearest scope first (Session > Label > Run, inheriting sibling Run
/// bindings), enforces bound domains and cross-origin `Authorization` drop on
/// `page.request` (`secret_headers` and `json_secrets`), and leaves zero
/// credential canaries in any Dataset, Export, Run trace, reply or log
/// (ADRs 0067, 0092, 0093, 0104 and 0118).
///
/// Covers: `story:4-110`
#[rstest::rstest]
#[case::http("http")]
#[case::browser("browser")]
fn label_secrets_isolate_session_pools_resolve_nearest_scope_and_never_leak(#[case] tier: &str) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let ca = proving_ground.description().ca.display().to_string();
    env.user_configuration(&format!("tls.trusted_cas.\"{COOKIE_HOST}\" = ['{ca}']\n"));
    let mut canaries = Canaries::new(env.seed());
    let tokens = PlantedTokens::plant(&mut canaries, &proving_ground);
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");

    let mut engine = attached_with(&env, Some(Duration::from_secs(90)), |command| {
        command
            .env(RUN_TOKEN_ENV, &tokens.run_token)
            .env(RUN_ONLY_ENV, &tokens.run_only)
            .env(LABEL_TOKEN_ENV, &tokens.label_token)
            .env(OTHER_LABEL_TOKEN_ENV, &tokens.other_label_token)
            .env(SESSION_TOKEN_ENV, &tokens.session_token)
            .env(BROWSERS_PATH_VARIABLE, &cache);
    });

    let account_1 = proving_ground.url(ENDPOINT_HOST, "/api/record?label=account-1");
    let account_2 = proving_ground.url(ENDPOINT_HOST, "/api/record?label=account-2");
    let account_page_req = proving_ground.url(ENDPOINT_HOST, "/api/record?label=account-page-req");
    let account_json_req = proving_ground.url(ENDPOINT_HOST, "/api/record?label=account-json-req");
    let unbound_page_req = proving_ground.url(ELSEWHERE_HOST, "/api/record?label=unbound");
    let redirect_target = proving_ground.url(ELSEWHERE_HOST, "/api/record?label=redirect-target");
    let cross_origin_x_api_redirect = proving_ground.url(
        ENDPOINT_HOST,
        &format!("/api/redirect/302?to={redirect_target}"),
    );
    let cookie_set = over_tls(&proving_ground, COOKIE_HOST, "/redirect/cookie");
    let cookie_account = over_tls(&proving_ground, COOKIE_HOST, "/target?label=account");
    let cookie_anon = over_tls(&proving_ground, COOKIE_HOST, "/target?label=anon");
    let other_1 = proving_ground.url(ENDPOINT_HOST, "/api/record?label=other-1");
    let run_bound_1 = proving_ground.url(ENDPOINT_HOST, "/api/record?label=run-bound-1");
    let anon_1 = proving_ground.url(ENDPOINT_HOST, "/api/record?label=anon-1");
    let anon_2 = proving_ground.url(ENDPOINT_HOST, "/api/record?label=anon-2");
    let session_url = proving_ground.url(ENDPOINT_HOST, "/api/record?scope=session");
    let run_id = format!("label-secrets-{tier}");

    let params = json!({
        "run_id": run_id,
        "datasets": [{ "name": "books" }],
        "seeds": [
            { "url": account_1, "label": "account", "secret_headers": bearer_header("api_token") },
            { "url": cookie_set, "label": "account" },
            { "url": anon_1, "label": "anonymous" },
            { "url": other_1, "label": "other_account", "secret_headers": bearer_header("api_token") },
            { "url": run_bound_1, "label": "run_bound", "secret_headers": bearer_header("api_token") },
            { "url": account_2, "label": "account", "secret_headers": bearer_header("api_token") },
            { "url": cookie_account, "label": "account" },
            { "url": anon_2, "label": "anonymous" },
            { "url": cookie_anon, "label": "anonymous" },
        ],
        "labels": {
            "account": {
                "settings": {
                    "secrets": {
                        "placeholders": {
                            "api_token": {
                                "reference": format!("env:{LABEL_TOKEN_ENV}"),
                                "domains": [BOUND_DOMAIN],
                            }
                        }
                    }
                }
            },
            "other_account": {
                "settings": {
                    "secrets": {
                        "placeholders": {
                            "api_token": {
                                "reference": format!("env:{OTHER_LABEL_TOKEN_ENV}"),
                                "domains": [BOUND_DOMAIN],
                            }
                        }
                    }
                }
            },
            "anonymous": {},
            "run_bound": {},
        },
        "settings": crawl_settings(&proving_ground, tier),
    });

    let mut sessions_by_label: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut replies: Vec<Value> = Vec::new();
    let mut unbound_error_code = Value::Null;
    let mut cross_origin_redirect_error_code = Value::Null;

    let finished = crawl_from(&mut engine, &params, &mut |inside, handle| {
        replies.push(handle.clone());
        let label = handle["crawl_request"]["label"]
            .as_str()
            .unwrap()
            .to_owned();
        let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
        let session_id = handle["session"]["id"].as_str().unwrap().to_owned();
        let page_id = handle["page_id"].as_str().unwrap().to_owned();
        sessions_by_label
            .entry(label.clone())
            .or_default()
            .insert(session_id.clone());

        if url == account_1 {
            // Handler's `page.request` on the Label's page uses the Label's
            // `api_token` override AND inherits the Run's `shared_token`.
            let req = inside.call(
                "page.request",
                &json!({
                    "page_id": page_id,
                    "url": account_page_req,
                    "secret_headers": {
                        "Authorization": {
                            "form": "value",
                            "placeholder": "api_token",
                            "prefix": "Bearer ",
                        },
                        "X-Shared": {
                            "form": "value",
                            "placeholder": "shared_token",
                        }
                    }
                }),
            );
            replies.push(req.clone());
            assert_eq!(
                req["result"]["status"],
                json!(200),
                "Label page.request with secret_headers must succeed on {tier}: {req}"
            );

            // Handler's `page.request` with `json_secrets` resolves Label's
            // `api_token` into the JSON body.
            let body_b64 = data_encoding::BASE64.encode(br#"{"token":"placeholder"}"#);
            let json_req = inside.call(
                "page.request",
                &json!({
                    "page_id": page_id,
                    "url": account_json_req,
                    "method": "POST",
                    "headers": { "Content-Type": "application/json" },
                    "post_data": body_b64,
                    "json_secrets": [{ "pointer": "/token", "placeholder": "api_token" }],
                }),
            );
            replies.push(json_req.clone());
            assert_eq!(
                json_req["result"]["status"],
                json!(200),
                "Label page.request with json_secrets must succeed on {tier}: {json_req}"
            );

            // Unbound domain fails with `secret_domain_not_allowed` before any send.
            let unbound = inside.call(
                "page.request",
                &json!({
                    "page_id": page_id,
                    "url": unbound_page_req,
                    "secret_headers": bearer_header("api_token"),
                }),
            );
            replies.push(unbound.clone());
            unbound_error_code = unbound["error"]["data"]["code"].clone();

            // Cross-origin redirect with non-Authorization secret header fails
            // with `secret_domain_not_allowed` before reaching the second host.
            let redirect_refused = inside.call(
                "page.request",
                &json!({
                    "page_id": page_id,
                    "url": cross_origin_x_api_redirect,
                    "secret_headers": {
                        "X-Api-Key": {
                            "form": "value",
                            "placeholder": "api_token",
                        }
                    }
                }),
            );
            replies.push(redirect_refused.clone());
            cross_origin_redirect_error_code = redirect_refused["error"]["data"]["code"].clone();

            // Session scope overrides both Run and Label bindings.
            session_override_request(inside, &run_id, &session_url, &mut replies);
        }

        inside.push(
            handle,
            "books",
            json!({
                "label": label,
                "session": session_id,
                "url": url,
                "status": handle["response"]["status"],
            }),
        );
        json!({ "result": {} })
    });
    replies.push(finished.clone());
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );

    let outcome_list = outcomes(&mut engine, &run_id);
    assert_eq!(outcome_list.len(), 9, "{outcome_list:?}");
    for (url, kind, err) in &outcome_list {
        assert_eq!(*kind, json!("succeeded"), "url={url} err={err}");
    }

    // Export Dataset in both JSONL and JSON formats to disk so the canary scan
    // verifies zero credentials appear in Datasets or Exports.
    let jsonl_path = env.folder().join(format!("books-{tier}.jsonl"));
    let json_path = env.folder().join(format!("books-{tier}.json"));
    for (format, path) in [("jsonl", &jsonl_path), ("json", &json_path)] {
        let exported = export(&mut engine, &run_id, format);
        replies.push(exported.clone());
        let export_id = &exported["result"]["export_id"];
        assert!(export_id.is_string(), "run.export failed: {exported}");
        let saved = save_as(&mut engine, export_id, path);
        replies.push(saved.clone());
        assert!(
            saved.get("result").is_some(),
            "export.save_as failed: {saved}"
        );
        let bytes = std::fs::read(path).unwrap();
        assert!(!bytes.is_empty(), "export file {format} must be non-empty");
    }

    let (rest, stderr) = engine.finish_with_stderr();
    replies.extend(rest);

    // 1. Session pools are strictly isolated per secret-bearing Label; anonymous
    //    and non-secret Labels share the Run's pool (`session-1`).
    assert_eq!(
        sessions_by_label["account"],
        BTreeSet::from(["account.session-1".to_owned()]),
        "{sessions_by_label:?}"
    );
    assert_eq!(
        sessions_by_label["other_account"],
        BTreeSet::from(["other_account.session-1".to_owned()]),
        "{sessions_by_label:?}"
    );
    assert_eq!(
        sessions_by_label["anonymous"],
        BTreeSet::from(["session-1".to_owned()]),
        "{sessions_by_label:?}"
    );
    assert_eq!(
        sessions_by_label["run_bound"],
        BTreeSet::from(["session-1".to_owned()]),
        "{sessions_by_label:?}"
    );
    assert!(sessions_by_label["account"].is_disjoint(&sessions_by_label["anonymous"]));
    assert!(sessions_by_label["account"].is_disjoint(&sessions_by_label["other_account"]));

    // Server-side cookie isolation across pools on both HTTP and browser tiers:
    // the `hop=1` cookie set inside `account.session-1` accompanies `account`'s
    // follow-up request and never appears on `anonymous`'s `session-1`.
    let account_cookie_reqs = requests_for(&proving_ground, COOKIE_HOST, "/target?label=account");
    assert_eq!(account_cookie_reqs.len(), 1, "{account_cookie_reqs:?}");
    assert_eq!(
        account_cookie_reqs[0]
            .cookies
            .iter()
            .find(|(name, _)| name == "hop")
            .map(|(_, value)| value.as_str()),
        Some("1"),
        "account pool Session must carry its own cookie: {account_cookie_reqs:?}"
    );
    let anon_cookie_reqs = requests_for(&proving_ground, COOKIE_HOST, "/target?label=anon");
    assert_eq!(anon_cookie_reqs.len(), 1, "{anon_cookie_reqs:?}");
    assert!(
        anon_cookie_reqs[0].cookies.is_empty(),
        "anonymous pool Session must never receive account's cookies: {anon_cookie_reqs:?}"
    );

    // 2. Proving ground's server-side record confirms exact credentials per
    //    scope (Session > Label > Run) and zero credentials on anonymous Label.
    let expected_label_auth = format!("Bearer {}", tokens.label_token);
    let expected_other_auth = format!("Bearer {}", tokens.other_label_token);
    let expected_run_auth = format!("Bearer {}", tokens.run_token);
    let expected_session_auth = format!("Bearer {}", tokens.session_token);

    for (path, expected_auth, expected_shared) in [
        (
            "/api/record?label=account-1",
            Some(expected_label_auth.as_str()),
            None,
        ),
        (
            "/api/record?label=account-2",
            Some(expected_label_auth.as_str()),
            None,
        ),
        (
            "/api/record?label=account-page-req",
            Some(expected_label_auth.as_str()),
            Some(tokens.run_only.as_str()),
        ),
        (
            "/api/record?label=other-1",
            Some(expected_other_auth.as_str()),
            None,
        ),
        (
            "/api/record?label=run-bound-1",
            Some(expected_run_auth.as_str()),
            None,
        ),
        ("/api/record?label=anon-1", None, None),
        ("/api/record?label=anon-2", None, None),
        (
            "/api/record?scope=session",
            Some(expected_session_auth.as_str()),
            None,
        ),
    ] {
        let reqs = requests_for(&proving_ground, ENDPOINT_HOST, path);
        assert_eq!(reqs.len(), 1, "expected 1 request for {path}, got {reqs:?}");
        assert_eq!(
            reqs[0].header("authorization"),
            expected_auth,
            "unexpected Authorization for {path}"
        );
        if let Some(shared) = expected_shared {
            assert_eq!(
                reqs[0].header("x-shared"),
                Some(shared),
                "Label must inherit sibling Run binding on {path}"
            );
        }
    }

    assert_eq!(unbound_error_code, json!("secret_domain_not_allowed"));
    assert_eq!(
        cross_origin_redirect_error_code,
        json!("secret_domain_not_allowed")
    );
    assert!(
        requests_for(&proving_ground, ELSEWHERE_HOST, "/api/record?label=unbound").is_empty(),
        "unbound host must receive zero requests"
    );
    assert!(
        requests_for(
            &proving_ground,
            ELSEWHERE_HOST,
            "/api/record?label=redirect-target"
        )
        .is_empty(),
        "cross-origin redirect target must receive zero requests for non-Authorization secret"
    );

    // 3. Sightings exist ONLY on ENDPOINT_HOST (Authorization, X-Shared,
    //    X-Api-Key on initial hop, and JSON body), Run trace exists, and zero
    //    canary bytes leak into any Dataset, Export, Run trace, reply or log.
    let sightings = canaries.sightings(&proving_ground).unwrap();
    assert!(
        !sightings.is_empty()
            && sightings
                .iter()
                .any(|s| s.part == "header:authorization" && s.placement == Placement::Planted)
            && sightings
                .iter()
                .any(|s| s.part == "body" && s.placement == Placement::Planted)
            && sightings.iter().any(|s| s.part == "header:x-shared")
            && sightings.iter().all(|s| {
                s.host == ENDPOINT_HOST
                    && matches!(
                        s.part.as_str(),
                        "header:authorization" | "header:x-shared" | "header:x-api-key" | "body"
                    )
            }),
        "unexpected canary sightings: {sightings:?}"
    );
    let provenance_path = HomeLayout::of(env.home()).run_trace(&run_id, RUN_TRACE_PROVENANCE);
    assert!(
        provenance_path.is_file(),
        "Run trace provenance file must exist at {}",
        provenance_path.display()
    );
    let excluded = chrome_for_testing_files(&cache);
    assert_no_canary_leaks(&canaries, &env, Some(&excluded), &replies, &stderr);
}
