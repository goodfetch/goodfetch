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
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, Canaries, Canary, Placement, ProvingGround, SecretKind, TestEnv,
    browser_cache, chrome_for_testing_files,
};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::exports::{export, save_as};
use crate::fetch_tiers::{outcomes, requests_for};
use crate::frontier::crawl_from;
use crate::{assert_no_canary_leaks, attached_with, bearer_header};

const SEED: u64 = 689;
const BOUND_DOMAIN: &str = "canaries.test";
const ENDPOINT_HOST: &str = "4.canaries.test";
const COOKIE_HOST: &str = "fetch-edge.test";
const UNBOUND_HOST: &str = "tiers.test";
const EXPIRED_CERT_HOST: &str = "expired.certificates.test";
const CERT_DOMAIN: &str = "certificates.test";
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
    let resolve: Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, addr)| (host.clone(), json!([addr])))
        .collect();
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

fn export_and_save(
    engine: &mut goodfetch_test_client::Attached,
    run_id: &str,
    format: &str,
    path: &Path,
    replies: &mut Vec<Value>,
) {
    let exported = export(engine, run_id, format);
    replies.push(exported.clone());
    let export_id = &exported["result"]["export_id"];
    assert!(export_id.is_string(), "run.export failed: {exported}");
    let saved = save_as(engine, export_id, path);
    replies.push(saved.clone());
    assert!(
        saved.get("result").is_some(),
        "export.save_as failed: {saved}"
    );
    let bytes = std::fs::read(path).unwrap();
    assert!(!bytes.is_empty(), "export file {format} must be non-empty");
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
/// bindings nearest scope first (`Label > Run` inheriting sibling Run bindings
/// and `Session > Run` via `run.new_session`), enforces bound domains on
/// `page.request` across direct hops and cross-origin redirects (`Authorization`,
/// `X-Api-Key`, `json_secrets` on `307` and `302` `POST -> GET`), and leaves
/// zero credential canaries in any Dataset, Export, Run trace, reply or log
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
    let unbound_page_req = proving_ground.url(UNBOUND_HOST, "/products/1?label=unbound");
    let redirect_target = proving_ground.url(UNBOUND_HOST, "/products/1?label=redirect-target");
    let auth_redirect_target =
        proving_ground.url(UNBOUND_HOST, "/products/1?label=auth-redirect-target");
    let json_307_target = proving_ground.url(UNBOUND_HOST, "/products/1?label=json-307-target");
    let json_302_target = proving_ground.url(UNBOUND_HOST, "/products/1?label=json-302-target");
    let cross_origin_x_api_redirect = proving_ground.url(
        ENDPOINT_HOST,
        &format!("/api/redirect/302?to={redirect_target}"),
    );
    let cross_origin_auth_redirect = proving_ground.url(
        ENDPOINT_HOST,
        &format!("/api/redirect/302?to={auth_redirect_target}"),
    );
    let cross_origin_json_307_redirect = proving_ground.url(
        ENDPOINT_HOST,
        &format!("/api/redirect/307?to={json_307_target}"),
    );
    let cross_origin_json_302_redirect = proving_ground.url(
        ENDPOINT_HOST,
        &format!("/api/redirect/302?to={json_302_target}"),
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
    let mut cross_origin_auth_redirect_error_code = Value::Null;
    let mut cross_origin_json_307_error_code = Value::Null;
    let mut cross_origin_json_302_status = Value::Null;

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

            // Cross-origin redirect with Authorization secret header also fails
            // with `secret_domain_not_allowed` on both `http` and `browser`
            // tiers before reaching the unbound host (ADR 0092).
            let auth_redirect_refused = inside.call(
                "page.request",
                &json!({
                    "page_id": page_id,
                    "url": cross_origin_auth_redirect,
                    "secret_headers": bearer_header("api_token"),
                }),
            );
            replies.push(auth_redirect_refused.clone());
            cross_origin_auth_redirect_error_code =
                auth_redirect_refused["error"]["data"]["code"].clone();

            // Body-preserving 307 redirect with `json_secrets` to an unbound
            // host fails with `secret_domain_not_allowed` with zero hits there.
            let json_307_refused = inside.call(
                "page.request",
                &json!({
                    "page_id": page_id,
                    "url": cross_origin_json_307_redirect,
                    "method": "POST",
                    "headers": { "Content-Type": "application/json" },
                    "post_data": body_b64,
                    "json_secrets": [{ "pointer": "/token", "placeholder": "api_token" }],
                }),
            );
            replies.push(json_307_refused.clone());
            cross_origin_json_307_error_code = json_307_refused["error"]["data"]["code"].clone();

            // 302 POST -> GET drops the JSON body before reaching the unbound
            // host, so the redirect completes with zero secret sightings there.
            let json_302 = inside.call(
                "page.request",
                &json!({
                    "page_id": page_id,
                    "url": cross_origin_json_302_redirect,
                    "method": "POST",
                    "headers": { "Content-Type": "application/json" },
                    "post_data": body_b64,
                    "json_secrets": [{ "pointer": "/token", "placeholder": "api_token" }],
                }),
            );
            replies.push(json_302.clone());
            cross_origin_json_302_status = json_302["result"]["status"].clone();

            // Session scope overrides the Run binding (`run.new_session`);
            // 3-layer `Session > Label > Run` stacking is covered in
            // `goodfetch-fetch-tier`'s `choice::tests`.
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
    assert!(
        outcome_list
            .iter()
            .all(|(_, kind, _)| *kind == json!("succeeded")),
        "every seed must succeed: {outcome_list:?}"
    );

    // Export Dataset in both JSONL and JSON formats to disk so the canary scan
    // verifies zero credentials appear in Datasets or Exports.
    let jsonl_path = env.folder().join(format!("books-{tier}.jsonl"));
    let json_path = env.folder().join(format!("books-{tier}.json"));
    export_and_save(&mut engine, &run_id, "jsonl", &jsonl_path, &mut replies);
    export_and_save(&mut engine, &run_id, "json", &json_path, &mut replies);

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
    //    scope (Session > Label > Run) and zero credentials on anonymous Label,
    //    checking `X-Shared` unconditionally on every request.
    let expected_label_auth = format!("Bearer {}", tokens.label_token);
    let expected_other_auth = format!("Bearer {}", tokens.other_label_token);
    let expected_run_auth = format!("Bearer {}", tokens.run_token);
    let expected_session_auth = format!("Bearer {}", tokens.session_token);

    let expected_wire = [
        (
            "/api/record?label=account-1",
            1usize,
            Some(expected_label_auth.as_str()),
            None,
        ),
        (
            "/api/record?label=account-2",
            1,
            Some(expected_label_auth.as_str()),
            None,
        ),
        (
            "/api/record?label=account-page-req",
            1,
            Some(expected_label_auth.as_str()),
            Some(tokens.run_only.as_str()),
        ),
        (
            "/api/record?label=other-1",
            1,
            Some(expected_other_auth.as_str()),
            None,
        ),
        (
            "/api/record?label=run-bound-1",
            1,
            Some(expected_run_auth.as_str()),
            None,
        ),
        ("/api/record?label=anon-1", 1, None, None),
        ("/api/record?label=anon-2", 1, None, None),
        (
            "/api/record?scope=session",
            1,
            Some(expected_session_auth.as_str()),
            None,
        ),
    ];
    let observed_wire: Vec<(&str, usize, Option<String>, Option<String>)> = expected_wire
        .iter()
        .map(|(path, _, _, _)| {
            let reqs = requests_for(&proving_ground, ENDPOINT_HOST, path);
            let auth = reqs
                .first()
                .and_then(|r| r.header("authorization").map(str::to_owned));
            let shared = reqs
                .first()
                .and_then(|r| r.header("x-shared").map(str::to_owned));
            (*path, reqs.len(), auth, shared)
        })
        .collect();
    let expected_owned: Vec<(&str, usize, Option<String>, Option<String>)> = expected_wire
        .iter()
        .map(|(path, count, auth, shared)| {
            (
                *path,
                *count,
                auth.map(str::to_owned),
                shared.map(str::to_owned),
            )
        })
        .collect();
    assert_eq!(observed_wire, expected_owned);

    assert_eq!(unbound_error_code, json!("secret_domain_not_allowed"));
    assert_eq!(
        cross_origin_redirect_error_code,
        json!("secret_domain_not_allowed")
    );
    assert_eq!(
        cross_origin_auth_redirect_error_code,
        json!("secret_domain_not_allowed")
    );
    assert_eq!(
        cross_origin_json_307_error_code,
        json!("secret_domain_not_allowed")
    );
    assert_eq!(cross_origin_json_302_status, json!(200));
    assert!(
        requests_for(&proving_ground, UNBOUND_HOST, "/products/1?label=unbound").is_empty(),
        "unbound host must receive zero requests"
    );
    assert!(
        requests_for(
            &proving_ground,
            UNBOUND_HOST,
            "/products/1?label=redirect-target"
        )
        .is_empty(),
        "cross-origin redirect target must receive zero requests for X-Api-Key secret"
    );
    assert!(
        requests_for(
            &proving_ground,
            UNBOUND_HOST,
            "/products/1?label=auth-redirect-target"
        )
        .is_empty(),
        "cross-origin redirect target must receive zero requests for Authorization secret"
    );
    assert!(
        requests_for(
            &proving_ground,
            UNBOUND_HOST,
            "/products/1?label=json-307-target"
        )
        .is_empty(),
        "cross-origin 307 redirect target must receive zero requests for json_secrets"
    );
    let json_302_reqs = requests_for(
        &proving_ground,
        UNBOUND_HOST,
        "/products/1?label=json-302-target",
    );
    assert_eq!(
        json_302_reqs.len(),
        1,
        "302 POST -> GET drops the JSON body and reaches target cleanly: {json_302_reqs:?}"
    );
    assert_eq!(json_302_reqs[0].method, "GET");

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

/// First-hop `page.request` carrying a Secret placeholder to an HTTPS host
/// covered by `tls.accept_invalid_certs` (`expired.certificates.test`) fails
/// closed with `secret_input_refused` (`invalid_certificate_exception`) on
/// both `http` and `browser` tiers before any handshake or secret transmission
/// leaves (ADR 0042).
///
/// Covers: `story:4-110`
#[rstest::rstest]
#[case::http("http")]
#[case::browser("browser")]
fn page_request_secret_refuses_invalid_certificate_exception_on_first_hop(#[case] tier: &str) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 1).unwrap();
    let mut canaries = Canaries::new(env.seed());
    let token = canaries
        .plant_through(&proving_ground, SecretKind::HeaderValue)
        .unwrap()
        .value()
        .to_owned();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");

    let mut engine = attached_with(&env, Some(Duration::from_secs(90)), |command| {
        command
            .env(LABEL_TOKEN_ENV, &token)
            .env(BROWSERS_PATH_VARIABLE, &cache);
    });

    let seed_url = proving_ground.url(ENDPOINT_HOST, "/api/record?label=tls-seed");
    let expired_url = over_tls(&proving_ground, EXPIRED_CERT_HOST, "/");
    let run_id = format!("label-secrets-tls-exception-{tier}");

    let mut settings = crawl_settings(&proving_ground, tier);
    settings["tls"] = json!({ "accept_invalid_certs": { CERT_DOMAIN: null } });

    let mut replies = Vec::new();
    let mut refused_reply = Value::Null;
    let finished = crawl_from(
        &mut engine,
        &json!({
            "run_id": run_id,
            "datasets": [{ "name": "books" }],
            "seeds": [{ "url": seed_url, "label": "account" }],
            "labels": {
                "account": {
                    "settings": {
                        "secrets": {
                            "placeholders": {
                                "api_token": {
                                    "reference": format!("env:{LABEL_TOKEN_ENV}"),
                                    "domains": [BOUND_DOMAIN, CERT_DOMAIN],
                                }
                            }
                        }
                    }
                }
            },
            "settings": settings,
        }),
        &mut |inside, handle| {
            replies.push(handle.clone());
            let page_id = handle["page_id"].as_str().unwrap().to_owned();
            let req = inside.call(
                "page.request",
                &json!({
                    "page_id": page_id,
                    "url": expired_url,
                    "secret_headers": bearer_header("api_token"),
                }),
            );
            replies.push(req.clone());
            refused_reply = req;
            inside.push(handle, "books", json!({ "url": seed_url }));
            json!({ "result": {} })
        },
    );
    replies.push(finished.clone());
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    let (rest, stderr) = engine.finish_with_stderr();
    replies.extend(rest);

    assert_eq!(
        refused_reply["error"]["data"]["code"],
        json!("secret_input_refused"),
        "first-hop secret page.request over tls.accept_invalid_certs must fail closed on {tier}: {refused_reply}"
    );
    assert_eq!(
        refused_reply["error"]["data"]["reason"],
        json!("invalid_certificate_exception"),
        "{refused_reply}"
    );
    assert!(
        requests_for(&proving_ground, EXPIRED_CERT_HOST, "/").is_empty(),
        "expired.certificates.test must receive zero requests on {tier}"
    );
    assert!(
        canaries.sightings(&proving_ground).unwrap().is_empty(),
        "zero secret canaries may reach the wire over an invalid-certificate exception on {tier}"
    );
    let excluded = chrome_for_testing_files(&cache);
    assert_no_canary_leaks(&canaries, &env, Some(&excluded), &replies, &stderr);
}

const LOGIN_CANARY_HOST: &str = "1.canaries.test";
const UNLISTED_STATUS_HOST: &str = "1.statuses.test";
const HTTP_ACCT_PW_ENV: &str = "GF_TEST_689_HTTP_ACCT_PW";
const HTTP_OTHER_PW_ENV: &str = "GF_TEST_689_HTTP_OTHER_PW";
const HTTP_RUN_PW_ENV: &str = "GF_TEST_689_HTTP_RUN_PW";
const HTTP_SESSION_PW_ENV: &str = "GF_TEST_689_HTTP_SESSION_PW";
const TYPED_RUN_PW_ENV: &str = "GF_TEST_689_TYPED_RUN_PW";
const TYPED_LABEL_PW_ENV: &str = "GF_TEST_689_TYPED_LABEL_PW";

fn sha256_hex(input: &str) -> String {
    data_encoding::HEXLOWER.encode(&Sha256::digest(input.as_bytes()))
}

const MD5_SHIFTS: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_CONSTANTS: [u32; 64] = [
    0xd76a_a478,
    0xe8c7_b756,
    0x2420_70db,
    0xc1bd_ceee,
    0xf57c_0faf,
    0x4787_c62a,
    0xa830_4613,
    0xfd46_9501,
    0x6980_98d8,
    0x8b44_f7af,
    0xffff_5bb1,
    0x895c_d7be,
    0x6b90_1122,
    0xfd98_7193,
    0xa679_438e,
    0x49b4_0821,
    0xf61e_2562,
    0xc040_b340,
    0x265e_5a51,
    0xe9b6_c7aa,
    0xd62f_105d,
    0x0244_1453,
    0xd8a1_e681,
    0xe7d3_fbc8,
    0x21e1_cde6,
    0xc337_07d6,
    0xf4d5_0d87,
    0x455a_14ed,
    0xa9e3_e905,
    0xfcef_a3f8,
    0x676f_02d9,
    0x8d2a_4c8a,
    0xfffa_3942,
    0x8771_f681,
    0x6d9d_6122,
    0xfde5_380c,
    0xa4be_ea44,
    0x4bde_cfa9,
    0xf6bb_4b60,
    0xbebf_bc70,
    0x289b_7ec6,
    0xeaa1_27fa,
    0xd4ef_3085,
    0x0488_1d05,
    0xd9d4_d039,
    0xe6db_99e5,
    0x1fa2_7cf8,
    0xc4ac_5665,
    0xf429_2244,
    0x432a_ff97,
    0xab94_23a7,
    0xfc93_a039,
    0x655b_59c3,
    0x8f0c_cc92,
    0xffef_f47d,
    0x8584_5dd1,
    0x6fa8_7e4f,
    0xfe2c_e6e0,
    0xa301_4314,
    0x4e08_11a1,
    0xf753_7e82,
    0xbd3a_f235,
    0x2ad7_d2bb,
    0xeb86_d391,
];

fn compress_md5_block(state: &mut [u32; 4], block: &[u8; 64]) {
    let (word_chunks, _) = block.as_chunks::<4>();
    let mut words = [0_u32; 16];
    for (word, bytes) in words.iter_mut().zip(word_chunks) {
        *word = u32::from_le_bytes(*bytes);
    }
    let [mut lane_a, mut lane_b, mut lane_c, mut lane_d] = *state;
    for round in 0..64 {
        let (mix, word_idx) = match round {
            0..=15 => ((lane_b & lane_c) | (!lane_b & lane_d), round),
            16..=31 => ((lane_d & lane_b) | (!lane_d & lane_c), (5 * round + 1) % 16),
            32..=47 => (lane_b ^ lane_c ^ lane_d, (3 * round + 5) % 16),
            _ => (lane_c ^ (lane_b | !lane_d), (7 * round) % 16),
        };
        let next = lane_b.wrapping_add(
            lane_a
                .wrapping_add(mix)
                .wrapping_add(MD5_CONSTANTS[round])
                .wrapping_add(words[word_idx])
                .rotate_left(MD5_SHIFTS[round]),
        );
        lane_a = lane_d;
        lane_d = lane_c;
        lane_c = lane_b;
        lane_b = next;
    }
    state[0] = state[0].wrapping_add(lane_a);
    state[1] = state[1].wrapping_add(lane_b);
    state[2] = state[2].wrapping_add(lane_c);
    state[3] = state[3].wrapping_add(lane_d);
}

fn md5_hex(input: &str) -> String {
    let data = input.as_bytes();
    let mut state = [0x6745_2301_u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    let (blocks, rem) = data.as_chunks::<64>();
    for block in blocks {
        compress_md5_block(&mut state, block);
    }
    let mut tail = [0_u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let tail_block_count = if rem.len() < 56 { 1 } else { 2 };
    let bit_len = u64::try_from(data.len()).unwrap().wrapping_mul(8);
    let len_offset = tail_block_count * 64 - 8;
    tail[len_offset..len_offset + 8].copy_from_slice(&bit_len.to_le_bytes());
    let (tail_blocks, _) = tail.as_chunks::<64>();
    for block in &tail_blocks[..tail_block_count] {
        compress_md5_block(&mut state, block);
    }
    let mut out = [0_u8; 16];
    let (out_words, _) = out.as_chunks_mut::<4>();
    for (slot, word) in out_words.iter_mut().zip(state) {
        *slot = word.to_le_bytes();
    }
    data_encoding::HEXLOWER.encode(&out)
}

fn register_basic_canary(canaries: &mut Canaries, id: &str, user: &str, password: &str) {
    let encoded = data_encoding::BASE64.encode(format!("{user}:{password}").as_bytes());
    canaries.add(Canary::known(
        id,
        SecretKind::HttpAuthenticationPassword,
        &encoded,
    ));
}

fn trust_ca_for_hosts(env: &TestEnv, proving_ground: &ProvingGround, hosts: &[&str]) {
    let ca = proving_ground.description().ca.display().to_string();
    let mut config = String::new();
    for host in hosts {
        let _ = writeln!(config, "tls.trusted_cas.\"{host}\" = ['{ca}']");
    }
    env.user_configuration(&config);
}

fn http_cred(username: &str, password_ref: &str, domains: &[&str]) -> Value {
    json!([{
        "username": username,
        "password": password_ref,
        "domains": domains,
    }])
}

/// Label-scoped `session.http_credentials` authenticates HTTP Basic and Digest
/// challenges across `http`, `browser_fetch` (including first-open browser
/// context propagation from the attempt's Label), and `browser` tiers, keeps
/// account and anonymous Session pools and cookies strictly isolated, exercises
/// SHA-256 / MD5 / `-sess` / multi-challenge / legacy no-qop Digest on the HTTP
/// tier, and leaves zero password or Basic-base64 canaries in any Dataset,
/// JSON/JSONL Export, Run trace, reply, or stderr (ADRs 0067, 0092 and 0093).
///
/// Covers: `story:4-110`
#[rstest::rstest]
#[case::http("http")]
#[case::browser_fetch("browser_fetch")]
#[case::browser("browser")]
fn label_http_credentials_authenticate_basic_and_digest_and_isolate_pools(#[case] tier: &str) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 10).unwrap();
    trust_ca_for_hosts(&env, &proving_ground, &[ENDPOINT_HOST]);
    let mut canaries = Canaries::new(env.seed());
    let acct_pw = canaries
        .plant(SecretKind::HttpAuthenticationPassword)
        .value()
        .to_owned();
    let other_pw = canaries
        .plant(SecretKind::HttpAuthenticationPassword)
        .value()
        .to_owned();
    register_basic_canary(&mut canaries, "basic-b64-acct", "acct-basic", &acct_pw);
    register_basic_canary(&mut canaries, "basic-b64-other", "other-basic", &other_pw);

    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let mut engine = attached_with(&env, Some(Duration::from_secs(90)), |command| {
        command
            .env(HTTP_ACCT_PW_ENV, &acct_pw)
            .env(HTTP_OTHER_PW_ENV, &other_pw)
            .env(BROWSERS_PATH_VARIABLE, &cache);
    });

    let acct_sha256 = sha256_hex(&acct_pw);
    let other_sha256 = sha256_hex(&other_pw);
    let acct_md5_ha1 = md5_hex(&format!("acct-basic:canaries:{acct_pw}"));
    let acct_sha256_ha1 = sha256_hex(&format!("acct-basic:canaries:{acct_pw}"));

    let acct_basic_path = format!(
        "/api/basic?user=acct-basic&pw_sha256={acct_sha256}&echo=1&set_cookie=acct_auth=from-basic"
    );
    let acct_req_path =
        format!("/api/basic?user=acct-basic&pw_sha256={acct_sha256}&echo=1&via=request");
    let acct_goto_path =
        format!("/api/digest?user=acct-basic&alg=md5&qop=auth&ha1={acct_md5_ha1}&via=goto");
    let acct_digest_seed_path =
        format!("/api/digest?user=acct-basic&alg=md5&qop=auth&ha1={acct_md5_ha1}&via=seed");
    let other_basic_path =
        format!("/api/basic?user=other-basic&pw_sha256={other_sha256}&echo=1&via=other");
    let anon_basic_path =
        format!("/api/basic?user=acct-basic&pw_sha256={acct_sha256}&echo=1&via=anon");
    let multi_digest_path =
        format!("/api/digest?user=acct-basic&multi=1&ha1={acct_sha256_ha1}&via=multi");
    let sha256_sess_path = format!(
        "/api/digest?user=acct-basic&alg=sha256-sess&qop=auth&ha1={acct_sha256_ha1}&via=sha256-sess"
    );
    let md5_sess_path = format!(
        "/api/digest?user=acct-basic&alg=md5-sess&qop=auth&ha1={acct_md5_ha1}&via=md5-sess"
    );
    let no_qop_path =
        format!("/api/digest?user=acct-basic&alg=md5&qop=none&ha1={acct_md5_ha1}&via=no-qop");

    let acct_basic_url = over_tls(&proving_ground, ENDPOINT_HOST, &acct_basic_path);
    let acct_req_url = over_tls(&proving_ground, ENDPOINT_HOST, &acct_req_path);
    let acct_goto_url = over_tls(&proving_ground, ENDPOINT_HOST, &acct_goto_path);
    let acct_digest_seed_url = over_tls(&proving_ground, ENDPOINT_HOST, &acct_digest_seed_path);
    let other_basic_url = over_tls(&proving_ground, ENDPOINT_HOST, &other_basic_path);
    let anon_basic_url = over_tls(&proving_ground, ENDPOINT_HOST, &anon_basic_path);
    let multi_digest_url = over_tls(&proving_ground, ENDPOINT_HOST, &multi_digest_path);
    let sha256_sess_url = over_tls(&proving_ground, ENDPOINT_HOST, &sha256_sess_path);
    let md5_sess_url = over_tls(&proving_ground, ENDPOINT_HOST, &md5_sess_path);
    let no_qop_url = over_tls(&proving_ground, ENDPOINT_HOST, &no_qop_path);

    let run_id = format!("label-http-auth-{tier}");
    let mut settings = crawl_settings(&proving_ground, tier);
    settings.as_object_mut().unwrap().remove("secrets");

    let mut sessions_by_label: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut statuses_by_label: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut replies = Vec::new();
    let finished = crawl_from(
        &mut engine,
        &json!({
            "run_id": run_id,
            "datasets": [{ "name": "books" }],
            "seeds": [
                { "url": acct_basic_url, "label": "account" },
                { "url": acct_digest_seed_url, "label": "account" },
                { "url": other_basic_url, "label": "other_account" },
                { "url": anon_basic_url, "label": "anonymous" },
            ],
            "labels": {
                "account": {
                    "settings": {
                        "session": {
                            "http_credentials": http_cred(
                                "acct-basic",
                                &format!("env:{HTTP_ACCT_PW_ENV}"),
                                &[BOUND_DOMAIN],
                            )
                        }
                    }
                },
                "other_account": {
                    "settings": {
                        "session": {
                            "http_credentials": http_cred(
                                "other-basic",
                                &format!("env:{HTTP_OTHER_PW_ENV}"),
                                &[BOUND_DOMAIN],
                            )
                        }
                    }
                },
                "anonymous": {},
            },
            "settings": settings,
        }),
        &mut |inside, handle| {
            replies.push(handle.clone());
            let label = handle["crawl_request"]["label"]
                .as_str()
                .unwrap()
                .to_owned();
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            let session_id = handle["session"]["id"].as_str().unwrap().to_owned();
            let page_id = handle["page_id"].as_str().unwrap().to_owned();
            let status = handle["response"]["status"].clone();
            sessions_by_label
                .entry(label.clone())
                .or_default()
                .insert(session_id.clone());
            statuses_by_label
                .entry(label.clone())
                .or_default()
                .push(status.clone());

            if url == acct_basic_url {
                let req = inside.call(
                    "page.request",
                    &json!({ "page_id": page_id, "url": acct_req_url }),
                );
                replies.push(req.clone());
                assert_eq!(
                    req["result"]["status"],
                    json!(200),
                    "Basic page.request must succeed on {tier}: {req}"
                );

                let nav = inside.call(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": acct_goto_url }),
                );
                replies.push(nav.clone());
                assert_eq!(
                    nav["result"]["response"]["status"],
                    json!(200),
                    "Digest page.goto must succeed on {tier}: {nav}"
                );

                if tier == "http" {
                    for (name, target) in [
                        ("multi", &multi_digest_url),
                        ("sha256-sess", &sha256_sess_url),
                        ("md5-sess", &md5_sess_url),
                        ("no-qop", &no_qop_url),
                    ] {
                        let resp = inside.call(
                            "page.request",
                            &json!({ "page_id": page_id, "url": target }),
                        );
                        replies.push(resp.clone());
                        assert_eq!(
                            resp["result"]["status"],
                            json!(200),
                            "HTTP Digest variant `{name}` must succeed: {resp}"
                        );
                    }
                }
            }

            inside.push(
                handle,
                "books",
                json!({
                    "label": label,
                    "session": session_id,
                    "url": url,
                    "status": status,
                }),
            );
            json!({ "result": {} })
        },
    );
    replies.push(finished.clone());
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );

    let jsonl_path = env.folder().join(format!("http-auth-{tier}.jsonl"));
    let json_path = env.folder().join(format!("http-auth-{tier}.json"));
    export_and_save(&mut engine, &run_id, "jsonl", &jsonl_path, &mut replies);
    export_and_save(&mut engine, &run_id, "json", &json_path, &mut replies);

    let (rest, stderr) = engine.finish_with_stderr();
    replies.extend(rest);

    assert_eq!(
        sessions_by_label["account"],
        BTreeSet::from(["account.session-1".to_owned()])
    );
    assert_eq!(
        sessions_by_label["other_account"],
        BTreeSet::from(["other_account.session-1".to_owned()])
    );
    assert_eq!(
        sessions_by_label["anonymous"],
        BTreeSet::from(["session-1".to_owned()])
    );

    assert_eq!(statuses_by_label["account"], vec![json!(200), json!(200)]);
    assert_eq!(statuses_by_label["other_account"], vec![json!(200)]);
    assert_eq!(statuses_by_label["anonymous"], vec![json!(401)]);

    let digest_reqs = requests_for(&proving_ground, ENDPOINT_HOST, &acct_digest_seed_path);
    assert!(
        digest_reqs.iter().any(|r| {
            r.cookies
                .iter()
                .any(|(k, v)| k == "acct_auth" && v == "from-basic")
        }),
        "account's follow-up Digest seed must carry account's Session cookie on {tier}: {digest_reqs:?}"
    );
    let other_reqs = requests_for(&proving_ground, ENDPOINT_HOST, &other_basic_path);
    assert!(
        other_reqs
            .iter()
            .all(|r| r.cookies.iter().all(|(k, _)| k != "acct_auth")),
        "other_account must never receive account's cookie on {tier}: {other_reqs:?}"
    );
    let anon_reqs = requests_for(&proving_ground, ENDPOINT_HOST, &anon_basic_path);
    assert_eq!(anon_reqs.len(), 1, "{anon_reqs:?}");
    assert!(
        anon_reqs[0].header("authorization").is_none(),
        "anonymous pool must send zero Authorization header on {tier}: {anon_reqs:?}"
    );
    assert!(
        anon_reqs[0].cookies.is_empty(),
        "anonymous pool must receive zero account cookies on {tier}: {anon_reqs:?}"
    );

    if tier == "http" {
        let multi_reqs = requests_for(&proving_ground, ENDPOINT_HOST, &multi_digest_path);
        assert!(
            multi_reqs.iter().any(|r| {
                r.header("authorization")
                    .is_some_and(|h| h.starts_with("Digest ") && h.contains("algorithm=SHA-256"))
            }),
            "multi-challenge must prefer SHA-256 Digest over MD5 and Basic: {multi_reqs:?}"
        );
    }

    let provenance_path = HomeLayout::of(env.home()).run_trace(&run_id, RUN_TRACE_PROVENANCE);
    assert!(provenance_path.is_file());
    let excluded = chrome_for_testing_files(&cache);
    assert_no_canary_leaks(&canaries, &env, Some(&excluded), &replies, &stderr);
}

/// Precedence `Session > Label > Run` holds simultaneously for
/// `session.http_credentials` and `secrets.placeholders` (including
/// `locator.fill` on `1.canaries.test/login` with a planted `TypedPassword`
/// canary), with zero canary leaks across `HttpAuthenticationPassword`,
/// `HeaderValue`, `TypedPassword`, and Basic base64 forms in Datasets, Exports,
/// Run traces, replies, and stderr (ADRs 0067, 0092 and 0093).
///
/// Covers: `story:4-110`
#[test]
fn label_secrets_precedence_session_over_label_over_run_with_http_auth_and_login_fill() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 20).unwrap();
    trust_ca_for_hosts(&env, &proving_ground, &[LOGIN_CANARY_HOST, ENDPOINT_HOST]);
    let mut canaries = Canaries::new(env.seed());

    let typed_plant = canaries
        .plant_through(&proving_ground, SecretKind::TypedPassword)
        .unwrap();
    let login_account = typed_plant.account().unwrap().clone();
    let run_typed_pw = canaries.plant(SecretKind::TypedPassword).value().to_owned();

    let tokens = PlantedTokens::plant(&mut canaries, &proving_ground);
    let run_http_pw = canaries
        .plant(SecretKind::HttpAuthenticationPassword)
        .value()
        .to_owned();
    let label_http_pw = canaries
        .plant(SecretKind::HttpAuthenticationPassword)
        .value()
        .to_owned();
    let session_http_pw = canaries
        .plant(SecretKind::HttpAuthenticationPassword)
        .value()
        .to_owned();
    register_basic_canary(&mut canaries, "basic-b64-run", "run-http", &run_http_pw);
    register_basic_canary(
        &mut canaries,
        "basic-b64-label",
        "label-http",
        &label_http_pw,
    );
    register_basic_canary(
        &mut canaries,
        "basic-b64-session",
        "session-http",
        &session_http_pw,
    );

    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let mut engine = attached_with(&env, Some(Duration::from_secs(90)), |command| {
        command
            .env(RUN_TOKEN_ENV, &tokens.run_token)
            .env(RUN_ONLY_ENV, &tokens.run_only)
            .env(LABEL_TOKEN_ENV, &tokens.label_token)
            .env(SESSION_TOKEN_ENV, &tokens.session_token)
            .env(HTTP_RUN_PW_ENV, &run_http_pw)
            .env(HTTP_ACCT_PW_ENV, &label_http_pw)
            .env(HTTP_SESSION_PW_ENV, &session_http_pw)
            .env(TYPED_RUN_PW_ENV, &run_typed_pw)
            .env(TYPED_LABEL_PW_ENV, &login_account.password)
            .env(BROWSERS_PATH_VARIABLE, &cache);
    });

    let label_basic_url = over_tls(
        &proving_ground,
        ENDPOINT_HOST,
        &format!(
            "/api/basic?user=label-http&pw_sha256={}&scope=label",
            sha256_hex(&label_http_pw)
        ),
    );
    let run_basic_url = over_tls(
        &proving_ground,
        ENDPOINT_HOST,
        &format!(
            "/api/basic?user=run-http&pw_sha256={}&scope=run",
            sha256_hex(&run_http_pw)
        ),
    );
    let session_basic_url = over_tls(
        &proving_ground,
        ENDPOINT_HOST,
        &format!(
            "/api/basic?user=session-http&pw_sha256={}&scope=session",
            sha256_hex(&session_http_pw)
        ),
    );
    let label_hdr_url = over_tls(
        &proving_ground,
        ENDPOINT_HOST,
        "/api/record?scope=label-hdr",
    );
    let session_hdr_url = over_tls(
        &proving_ground,
        ENDPOINT_HOST,
        "/api/record?scope=session-hdr",
    );
    let login_url = over_tls(&proving_ground, LOGIN_CANARY_HOST, "/login");

    let run_id = "label-secrets-precedence-full";
    let mut settings = crawl_settings(&proving_ground, "browser");
    settings["session"]["http_credentials"] = http_cred(
        "run-http",
        &format!("env:{HTTP_RUN_PW_ENV}"),
        &[BOUND_DOMAIN],
    );
    settings["secrets"]["placeholders"]["login_pw"] = json!({
        "reference": format!("env:{TYPED_RUN_PW_ENV}"),
        "domains": [BOUND_DOMAIN],
    });

    let mut replies = Vec::new();
    let mut logged_in_text = String::new();
    let mut logged_in_title = String::new();
    let finished = crawl_from(
        &mut engine,
        &json!({
            "run_id": run_id,
            "datasets": [{ "name": "books" }],
            "seeds": [
                { "url": label_basic_url, "label": "account" },
                { "url": login_url, "label": "account" },
                { "url": run_basic_url, "label": "run_bound" },
            ],
            "labels": {
                "account": {
                    "settings": {
                        "session": {
                            "http_credentials": http_cred(
                                "label-http",
                                &format!("env:{HTTP_ACCT_PW_ENV}"),
                                &[BOUND_DOMAIN],
                            )
                        },
                        "secrets": {
                            "placeholders": {
                                "api_token": {
                                    "reference": format!("env:{LABEL_TOKEN_ENV}"),
                                    "domains": [BOUND_DOMAIN],
                                },
                                "login_pw": {
                                    "reference": format!("env:{TYPED_LABEL_PW_ENV}"),
                                    "domains": [BOUND_DOMAIN],
                                },
                            }
                        }
                    }
                },
                "run_bound": {},
            },
            "settings": settings,
        }),
        &mut |inside, handle| {
            replies.push(handle.clone());
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            let page_id = handle["page_id"].as_str().unwrap().to_owned();
            let status = handle["response"]["status"].clone();

            if url == label_basic_url {
                assert_eq!(
                    status,
                    json!(200),
                    "Label HTTP Basic must override Run: {handle}"
                );
                let hdr_req = inside.call(
                    "page.request",
                    &json!({
                        "page_id": page_id,
                        "url": label_hdr_url,
                        "secret_headers": {
                            "Authorization": {
                                "form": "value",
                                "placeholder": "api_token",
                                "prefix": "Bearer ",
                            },
                            "X-Shared": {
                                "form": "value",
                                "placeholder": "shared_token",
                            },
                        }
                    }),
                );
                replies.push(hdr_req.clone());
                assert_eq!(hdr_req["result"]["status"], json!(200), "{hdr_req}");

                let opened_session = inside.call(
                    "run.new_session",
                    &json!({
                        "run_id": run_id,
                        "settings": {
                            "session": {
                                "http_credentials": http_cred(
                                    "session-http",
                                    &format!("env:{HTTP_SESSION_PW_ENV}"),
                                    &[BOUND_DOMAIN],
                                )
                            },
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
                    .unwrap()
                    .to_owned();
                let opened_page =
                    inside.call("session.new_page", &json!({ "session_id": session_id }));
                replies.push(opened_page.clone());
                let session_page_id = opened_page["result"]["page_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();

                let s_basic = inside.call(
                    "page.goto",
                    &json!({ "page_id": session_page_id, "url": session_basic_url }),
                );
                replies.push(s_basic.clone());
                assert_eq!(
                    s_basic["result"]["response"]["status"],
                    json!(200),
                    "Session HTTP Basic must override Label and Run: {s_basic}"
                );
                let s_hdr = inside.call(
                    "page.request",
                    &json!({
                        "page_id": session_page_id,
                        "url": session_hdr_url,
                        "secret_headers": bearer_header("api_token"),
                    }),
                );
                replies.push(s_hdr.clone());
                assert_eq!(s_hdr["result"]["status"], json!(200), "{s_hdr}");
                let closed = inside.call("session.close", &json!({ "session_id": session_id }));
                replies.push(closed);
            } else if url == login_url {
                let fill_user = inside.call(
                    "locator.fill",
                    &json!({
                        "locator": { "page_id": page_id, "selector": "input[name=\"username\"]" },
                        "value": login_account.username,
                    }),
                );
                replies.push(fill_user.clone());
                assert!(fill_user.get("result").is_some(), "{fill_user}");

                let fill_pw = inside.call(
                    "locator.fill",
                    &json!({
                        "locator": { "page_id": page_id, "selector": "input[name=\"password\"]" },
                        "value": "",
                        "secret": "login_pw",
                    }),
                );
                replies.push(fill_pw.clone());
                assert!(fill_pw.get("result").is_some(), "{fill_pw}");

                let clicked = inside.call(
                    "locator.click",
                    &json!({
                        "locator": { "page_id": page_id, "selector": "button[type=\"submit\"]" }
                    }),
                );
                replies.push(clicked.clone());
                assert!(clicked.get("result").is_some(), "{clicked}");

                let waited = inside.call(
                    "page.wait_for_url",
                    &json!({
                        "page_id": page_id,
                        "url": { "kind": "glob", "pattern": "**/account" },
                    }),
                );
                replies.push(waited.clone());
                assert!(waited.get("result").is_some(), "{waited}");

                let formats = inside.call(
                    "page.formats",
                    &json!({ "page_id": page_id, "formats": { "text": true, "metadata": true } }),
                );
                replies.push(formats.clone());
                assert!(formats.get("result").is_some(), "{formats}");
                logged_in_title = formats["result"]["metadata"]["title"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                logged_in_text = formats["result"]["text"].as_str().unwrap_or("").to_owned();
            } else if url == run_basic_url {
                assert_eq!(
                    status,
                    json!(200),
                    "Run HTTP Basic fallback must succeed: {handle}"
                );
            }

            inside.push(handle, "books", json!({ "url": url, "status": status }));
            json!({ "result": {} })
        },
    );
    replies.push(finished.clone());
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    assert_eq!(
        logged_in_title, "Your account",
        "login form submission must reach /account page title: {logged_in_title:?}"
    );
    assert!(
        matches!(
            logged_in_text.trim(),
            "acorn" | "bramble" | "clover" | "dew" | "fern" | "heather" | "moss" | "thistle"
        ),
        "login form submission must reach /account canary word: {logged_in_text:?}"
    );

    let outcome_list = outcomes(&mut engine, run_id);
    assert_eq!(outcome_list.len(), 3, "{outcome_list:?}");
    assert!(
        outcome_list
            .iter()
            .all(|(_, kind, _)| *kind == json!("succeeded")),
        "{outcome_list:?}"
    );

    let jsonl_path = env.folder().join("precedence.jsonl");
    let json_path = env.folder().join("precedence.json");
    export_and_save(&mut engine, run_id, "jsonl", &jsonl_path, &mut replies);
    export_and_save(&mut engine, run_id, "json", &json_path, &mut replies);

    let (rest, stderr) = engine.finish_with_stderr();
    replies.extend(rest);

    let sightings = canaries.sightings(&proving_ground).unwrap();
    assert!(
        sightings.iter().any(|s| s.host == LOGIN_CANARY_HOST
            && s.part == "body"
            && s.placement == Placement::Planted),
        "TypedPassword must land in 1.canaries.test/login body: {sightings:?}"
    );
    assert!(
        sightings.iter().any(|s| s.host == ENDPOINT_HOST
            && s.part == "header:authorization"
            && s.placement == Placement::Planted),
        "HeaderValue api_token must land in 4.canaries.test Authorization: {sightings:?}"
    );
    assert!(
        sightings
            .iter()
            .any(|s| s.host == ENDPOINT_HOST && s.part == "header:x-shared"),
        "Run-inherited shared_token must land in 4.canaries.test X-Shared: {sightings:?}"
    );
    assert!(
        sightings.iter().all(|s| {
            (s.host == LOGIN_CANARY_HOST && s.part == "body" && s.placement == Placement::Planted)
                || (s.host == ENDPOINT_HOST
                    && ((s.part == "header:authorization" && s.placement == Placement::Planted)
                        || s.part == "header:x-shared"))
        }),
        "unexpected canary sightings: {sightings:?}"
    );

    let provenance_path = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PROVENANCE);
    assert!(provenance_path.is_file());
    let excluded = chrome_for_testing_files(&cache);
    assert_no_canary_leaks(&canaries, &env, Some(&excluded), &replies, &stderr);
}

/// `http` and `browser_fetch` `session.http_credentials` refuses plain `http:`
/// (`plain_http`) and `tls.accept_invalid_certs` hosts
/// (`invalid_certificate_exception`) before resolving or retrying, leaves
/// unlisted 401 hosts untouched without sending credentials, stops after a
/// single authenticated retry on wrong credentials (no loop), and never leaks
/// `Authorization` across a cross-origin redirect on crawl seeds,
/// `page.request`, or `page.goto` (ADRs 0042, 0067, 0092 and 0118).
///
/// Covers: `story:4-110`
#[rstest::rstest]
#[case::http("http")]
#[case::browser_fetch("browser_fetch")]
fn http_tier_http_credentials_refusals_no_loop_and_cross_origin_redirect_no_leak(
    #[case] tier: &str,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 30).unwrap();
    trust_ca_for_hosts(
        &env,
        &proving_ground,
        &[ENDPOINT_HOST, UNLISTED_STATUS_HOST, UNBOUND_HOST],
    );
    let mut canaries = Canaries::new(env.seed());
    let acct_pw = canaries
        .plant(SecretKind::HttpAuthenticationPassword)
        .value()
        .to_owned();
    register_basic_canary(&mut canaries, "basic-b64-refusals", "acct", &acct_pw);
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");

    let mut engine = attached_with(&env, Some(Duration::from_secs(90)), |command| {
        command
            .env(HTTP_ACCT_PW_ENV, &acct_pw)
            .env(BROWSERS_PATH_VARIABLE, &cache);
    });

    let pw_sha256 = sha256_hex(&acct_pw);
    let ok_seed_url = over_tls(
        &proving_ground,
        ENDPOINT_HOST,
        &format!("/api/basic?user=acct&pw_sha256={pw_sha256}&case=ok"),
    );
    let plain_seed_path = format!("/api/basic?user=acct&pw_sha256={pw_sha256}&case=plain-seed");
    let plain_seed_url = proving_ground.url(ENDPOINT_HOST, &plain_seed_path);
    let plain_req_path = format!("/api/basic?user=acct&pw_sha256={pw_sha256}&case=plain-req");
    let plain_req_url = proving_ground.url(ENDPOINT_HOST, &plain_req_path);
    let plain_goto_path = format!("/api/basic?user=acct&pw_sha256={pw_sha256}&case=plain-goto");
    let plain_goto_url = proving_ground.url(ENDPOINT_HOST, &plain_goto_path);

    let tls_exc_url = over_tls(&proving_ground, EXPIRED_CERT_HOST, "/auth/basic");
    let unlisted_tls_url = over_tls(&proving_ground, UNLISTED_STATUS_HOST, "/errors/401");
    let unlisted_plain_url = proving_ground.url(UNLISTED_STATUS_HOST, "/errors/401");

    let wrong_seed_path =
        format!("/api/basic?user=wrong-user&pw_sha256={pw_sha256}&case=wrong-seed");
    let wrong_seed_url = over_tls(&proving_ground, ENDPOINT_HOST, &wrong_seed_path);
    let wrong_req_path = format!("/api/basic?user=wrong-user&pw_sha256={pw_sha256}&case=wrong-req");
    let wrong_req_url = over_tls(&proving_ground, ENDPOINT_HOST, &wrong_req_path);

    let seed_redir_target = over_tls(&proving_ground, UNBOUND_HOST, "/products/1?from=seed");
    let req_redir_target = over_tls(&proving_ground, UNBOUND_HOST, "/products/1?from=req");
    let goto_redir_target = over_tls(&proving_ground, UNBOUND_HOST, "/products/1?from=goto");
    let redir_seed_url = over_tls(
        &proving_ground,
        ENDPOINT_HOST,
        &format!("/api/basic?user=acct&pw_sha256={pw_sha256}&redirect={seed_redir_target}"),
    );
    let redir_req_url = over_tls(
        &proving_ground,
        ENDPOINT_HOST,
        &format!("/api/basic?user=acct&pw_sha256={pw_sha256}&redirect={req_redir_target}"),
    );
    let redir_goto_url = over_tls(
        &proving_ground,
        ENDPOINT_HOST,
        &format!("/api/basic?user=acct&pw_sha256={pw_sha256}&redirect={goto_redir_target}"),
    );

    let run_id = format!("label-http-auth-refusals-{tier}");
    let mut settings = crawl_settings(&proving_ground, tier);
    settings.as_object_mut().unwrap().remove("secrets");
    settings["tls"] = json!({ "accept_invalid_certs": { CERT_DOMAIN: null } });

    let mut replies = Vec::new();
    let mut plain_req_reply = Value::Null;
    let mut plain_goto_reply = Value::Null;
    let mut tls_req_reply = Value::Null;
    let mut unlisted_req_reply = Value::Null;
    let mut wrong_req_reply = Value::Null;
    let mut redir_req_reply = Value::Null;
    let mut redir_goto_reply = Value::Null;
    let mut seed_statuses: BTreeMap<String, Value> = BTreeMap::new();

    let finished = crawl_from(
        &mut engine,
        &json!({
            "run_id": run_id,
            "datasets": [{ "name": "books" }],
            "seeds": [
                { "url": ok_seed_url, "label": "account" },
                { "url": plain_seed_url, "label": "account" },
                { "url": tls_exc_url, "label": "account" },
                { "url": unlisted_tls_url, "label": "account" },
                { "url": wrong_seed_url, "label": "account" },
                { "url": redir_seed_url, "label": "account" },
            ],
            "labels": {
                "account": {
                    "settings": {
                        "session": {
                            "http_credentials": http_cred(
                                "acct",
                                &format!("env:{HTTP_ACCT_PW_ENV}"),
                                &[BOUND_DOMAIN, CERT_DOMAIN],
                            )
                        }
                    }
                }
            },
            "settings": settings,
        }),
        &mut |inside, handle| {
            replies.push(handle.clone());
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            let page_id = handle["page_id"].as_str().unwrap().to_owned();
            let status = handle["response"]["status"].clone();
            seed_statuses.insert(url.clone(), status.clone());

            if url == ok_seed_url {
                plain_req_reply = inside.call(
                    "page.request",
                    &json!({ "page_id": page_id, "url": plain_req_url }),
                );
                replies.push(plain_req_reply.clone());

                plain_goto_reply = inside.call(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": plain_goto_url }),
                );
                replies.push(plain_goto_reply.clone());

                tls_req_reply = inside.call(
                    "page.request",
                    &json!({ "page_id": page_id, "url": tls_exc_url }),
                );
                replies.push(tls_req_reply.clone());

                unlisted_req_reply = inside.call(
                    "page.request",
                    &json!({ "page_id": page_id, "url": unlisted_plain_url }),
                );
                replies.push(unlisted_req_reply.clone());

                wrong_req_reply = inside.call(
                    "page.request",
                    &json!({ "page_id": page_id, "url": wrong_req_url }),
                );
                replies.push(wrong_req_reply.clone());

                redir_req_reply = inside.call(
                    "page.request",
                    &json!({ "page_id": page_id, "url": redir_req_url }),
                );
                replies.push(redir_req_reply.clone());

                redir_goto_reply = inside.call(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": redir_goto_url }),
                );
                replies.push(redir_goto_reply.clone());
            }

            inside.push(handle, "books", json!({ "url": url, "status": status }));
            json!({ "result": {} })
        },
    );
    replies.push(finished.clone());
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );

    let outcome_map: BTreeMap<String, (Value, Value)> = outcomes(&mut engine, &run_id)
        .into_iter()
        .map(|(url, kind, code)| (url, (kind, code)))
        .collect();
    assert_eq!(
        outcome_map[&plain_seed_url],
        (json!("failed"), json!("secret_input_refused")),
        "{outcome_map:?}"
    );
    assert_eq!(
        outcome_map[&tls_exc_url],
        (json!("failed"), json!("secret_input_refused")),
        "{outcome_map:?}"
    );
    assert_eq!(outcome_map[&unlisted_tls_url].0, json!("succeeded"));
    assert_eq!(outcome_map[&wrong_seed_url].0, json!("succeeded"));
    assert_eq!(outcome_map[&redir_seed_url].0, json!("succeeded"));

    let jsonl_path = env.folder().join(format!("refusals-{tier}.jsonl"));
    let json_path = env.folder().join(format!("refusals-{tier}.json"));
    export_and_save(&mut engine, &run_id, "jsonl", &jsonl_path, &mut replies);
    export_and_save(&mut engine, &run_id, "json", &json_path, &mut replies);

    let (rest, stderr) = engine.finish_with_stderr();
    replies.extend(rest);

    assert_eq!(
        plain_req_reply["error"]["data"]["code"],
        json!("secret_input_refused")
    );
    assert_eq!(
        plain_req_reply["error"]["data"]["reason"],
        json!("plain_http")
    );
    assert_eq!(
        plain_goto_reply["error"]["data"]["code"],
        json!("secret_input_refused")
    );
    assert_eq!(
        plain_goto_reply["error"]["data"]["reason"],
        json!("plain_http")
    );
    for path in [&plain_seed_path, &plain_req_path, &plain_goto_path] {
        let reqs = requests_for(&proving_ground, ENDPOINT_HOST, path);
        assert_eq!(
            reqs.len(),
            1,
            "plain HTTP must not retry on {path}: {reqs:?}"
        );
        assert!(
            reqs[0].header("authorization").is_none(),
            "plain HTTP must never receive Authorization on {path}: {reqs:?}"
        );
    }

    assert_eq!(
        tls_req_reply["error"]["data"]["code"],
        json!("secret_input_refused")
    );
    assert_eq!(
        tls_req_reply["error"]["data"]["reason"],
        json!("invalid_certificate_exception")
    );
    let tls_reqs = requests_for(&proving_ground, EXPIRED_CERT_HOST, "/auth/basic");
    assert_ne!(
        tls_reqs,
        [] as [goodfetch_test_support::ObservedRequest; 0],
        "expected TLS request to {EXPIRED_CERT_HOST}"
    );
    assert!(
        tls_reqs.iter().all(|r| r.header("authorization").is_none()),
        "tls.accept_invalid_certs host must never receive Authorization: {tls_reqs:?}"
    );

    assert_eq!(seed_statuses[&unlisted_tls_url], json!(401));
    assert_eq!(unlisted_req_reply["result"]["status"], json!(401));
    let unlisted_reqs = requests_for(&proving_ground, UNLISTED_STATUS_HOST, "/errors/401");
    assert_eq!(unlisted_reqs.len(), 2, "{unlisted_reqs:?}");
    assert!(
        unlisted_reqs
            .iter()
            .all(|r| r.header("authorization").is_none()),
        "unlisted 401 host must never receive Authorization: {unlisted_reqs:?}"
    );

    assert_eq!(seed_statuses[&wrong_seed_url], json!(401));
    assert_eq!(wrong_req_reply["result"]["status"], json!(401));
    for path in [&wrong_seed_path, &wrong_req_path] {
        let reqs = requests_for(&proving_ground, ENDPOINT_HOST, path);
        assert_eq!(
            reqs.len(),
            2,
            "wrong credentials must retry once (2 wire requests) on {path}: {reqs:?}"
        );
        // `http` has no preemptive auth cache; `browser_fetch` reuses Chromium's
        // RFC 7617 protection-space cache on `/api/` after `ok_seed_url`
        // authenticated on `ENDPOINT_HOST`, so `reqs[0]` may already carry
        // `Authorization`, while the second challenge still cancels without looping.
        if tier == "http" {
            assert!(reqs[0].header("authorization").is_none());
        }
        assert!(reqs[1].header("authorization").is_some());
    }

    assert_eq!(seed_statuses[&redir_seed_url], json!(200));
    assert_eq!(redir_req_reply["result"]["status"], json!(200));
    assert_eq!(redir_goto_reply["result"]["response"]["status"], json!(200));
    for path in [
        "/products/1?from=seed",
        "/products/1?from=req",
        "/products/1?from=goto",
    ] {
        let reqs = requests_for(&proving_ground, UNBOUND_HOST, path);
        assert_eq!(
            reqs.len(),
            1,
            "redirect target {path} must be reached once: {reqs:?}"
        );
        assert!(
            reqs[0].header("authorization").is_none(),
            "cross-origin redirect target {path} must never receive Authorization: {reqs:?}"
        );
    }

    let provenance_path = HomeLayout::of(env.home()).run_trace(&run_id, RUN_TRACE_PROVENANCE);
    assert!(provenance_path.is_file());
    let excluded = chrome_for_testing_files(&cache);
    assert_no_canary_leaks(&canaries, &env, Some(&excluded), &replies, &stderr);
}
