//! Hooks in code at the request and page stages (ADR 0104), on Foxhound's
//! executable against the Proving ground and Chrome for Testing: on the
//! `browser` tier, each stage's Hooks run in the order the crawl declared
//! them, before request and before navigation before the site sees the
//! request, after response and after navigation once it answered, and page
//! ready just before the handler.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::time::Duration;

use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, Canaries, Output, Placement, ProvingGround, SecretKind, TestEnv,
    browser_cache,
};
use serde_json::{Map, Value, json};
use url::Url;

use crate::attached_with;
use crate::fetch_tiers::{engine, outcomes, requests_for, settings};
use crate::frontier::crawl_from;

/// The Proving ground's seed.
const SEED: u64 = 767;

/// A static listing the crawl reaches.
const HOST: &str = "catalog.test";
const PATH: &str = "/catalog/1";

/// A request on a forced `browser` tier goes through a Hook at each of the
/// five request and page stages, two at before request, in the order
/// declared, each seeing the site as its stage says: the request not yet
/// sent before request and before navigation, answered from after
/// response on; then the handler, once.
///
/// Covers: story:3-168
#[test]
fn a_browser_requests_hooks_run_at_each_stage_in_order_around_its_navigation() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let hook = |name: &str, stage: &str| json!({ "name": name, "stage": stage });

    let mut seen = Vec::new();
    crawl_from(
        &mut engine,
        &json!({
            "run_id": "hooks-browser",
            "seeds": [{ "url": proving_ground.url(HOST, PATH), "label": "listing" }],
            "labels": { "listing": {} },
            "settings": settings(
                &proving_ground,
                &json!({
                    "fetch": { "tier": "browser" },
                    "site_preferences": { "respect_robots_txt": false },
                }),
            ),
            "hooks": [
                hook("ready", "page_ready"),
                hook("landed", "after_navigation"),
                hook("look", "after_response"),
                hook("sign", "before_request"),
                hook("steer", "before_navigation"),
                hook("seal", "before_request"),
            ],
        }),
        &mut |_, params| {
            let sent = requests_for(&proving_ground, HOST, PATH).len();
            if params.get("hook").is_some() {
                seen.push((params["stage"].clone(), params["hook"].clone(), sent));
                json!({ "result": {} })
            } else {
                seen.push((json!("handler"), Value::Null, sent));
                json!({ "result": { "records": [] } })
            }
        },
    );
    let ended = outcomes(&mut engine, "hooks-browser");
    assert!(engine.finished());

    assert_eq!(
        (seen, ended),
        (
            vec![
                (json!("before_request"), json!("sign"), 0),
                (json!("before_request"), json!("seal"), 0),
                (json!("before_navigation"), json!("steer"), 0),
                (json!("after_response"), json!("look"), 1),
                (json!("after_navigation"), json!("landed"), 1),
                (json!("page_ready"), json!("ready"), 1),
                (json!("handler"), Value::Null, 1),
            ],
            vec![(
                proving_ground.url(HOST, PATH),
                json!("succeeded"),
                Value::Null
            )],
        )
    );
}

const HOOK_BOUND_DOMAIN: &str = "canaries.test";
const HOOK_ENDPOINT_HOST: &str = "4.canaries.test";
const HOOK_RECORD_PATH: &str = "/api/record";
const HOOK_ELSEWHERE_HOST: &str = "elsewhere.test";
const HOOK_SECRET_ENV: &str = "GF_TEST_HOOK_SECRET";
const HOOK_RUN_SECRET_ENV: &str = "GF_TEST_HOOK_RUN_SECRET";
const HOOK_OTHER_SECRET_ENV: &str = "GF_TEST_HOOK_OTHER_SECRET";

fn hook_settings(proving_ground: &ProvingGround, tier: &str, run_placeholders: &Value) -> Value {
    let address = proving_ground.address().ip().to_string();
    let mut resolve: Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, addr)| (host.clone(), json!([addr])))
        .collect();
    resolve.insert(HOOK_ELSEWHERE_HOST.to_owned(), json!([address]));
    let private_ranges: Vec<String> = resolve.keys().cloned().collect();
    json!({
        "network": { "resolve": resolve },
        "egress": { "private_ranges": private_ranges },
        "fetch": { "tier": tier },
        "crawl": {
            "scope": { "strategy": "all" },
            "content_types": ["text/html", "application/json"],
        },
        "site_preferences": { "respect_robots_txt": false },
        "secrets": { "placeholders": run_placeholders },
    })
}

fn redirect_url(
    proving_ground: &ProvingGround,
    status: u16,
    target_host: &str,
    target_path: &str,
) -> String {
    let mut url =
        Url::parse(&proving_ground.url(HOOK_ENDPOINT_HOST, &format!("/api/redirect/{status}")))
            .unwrap();
    let target = proving_ground.url(target_host, target_path);
    url.query_pairs_mut().append_pair("to", &target);
    url.into()
}

fn bound_secret_crawl_params(proving_ground: &ProvingGround, target_url: &str) -> Value {
    json!({
        "run_id": "hook-secret-bound",
        "datasets": [{ "name": "default" }],
        "seeds": [{ "url": target_url, "label": "authed" }],
        "labels": {
            "authed": {
                "settings": {
                    "secrets": {
                        "placeholders": {
                            "api_token": {
                                "reference": format!("env:{HOOK_SECRET_ENV}"),
                                "domains": [HOOK_BOUND_DOMAIN],
                            }
                        }
                    }
                }
            }
        },
        "settings": hook_settings(
            proving_ground,
            "http",
            &json!({
                "api_token": {
                    "reference": format!("env:{HOOK_RUN_SECRET_ENV}"),
                    "domains": [HOOK_BOUND_DOMAIN],
                },
                "other_token": {
                    "reference": format!("env:{HOOK_OTHER_SECRET_ENV}"),
                    "domains": [HOOK_BOUND_DOMAIN],
                },
            }),
        ),
        "hooks": [
            { "name": "sign", "stage": "before_request" },
            { "name": "inspect_and_overwrite", "stage": "before_request" },
            { "name": "after_look", "stage": "after_response" },
        ],
    })
}

fn answer_bound_secret_hook(hook: &str) -> Value {
    match hook {
        "sign" => json!({
            "result": {
                "secret_headers": {
                    "Authorization": {
                        "form": "value",
                        "placeholder": "api_token",
                        "prefix": "Bearer ",
                    }
                }
            }
        }),
        "inspect_and_overwrite" => json!({
            "result": {
                "headers": {
                    "Authorization": "Bearer plain-overwrite-attempt",
                    "X-Added-By-Second": "kept",
                },
                "secret_headers": {
                    "authorization": {
                        "form": "value",
                        "placeholder": "other_token",
                        "prefix": "Bearer ",
                    }
                }
            }
        }),
        _ => json!({ "result": {} }),
    }
}

fn assert_no_secret_leaks(canaries: &Canaries, env: &TestEnv, replies: &[Value], stderr: &str) {
    let replies_bytes = serde_json::to_vec(replies).unwrap();
    let files = crate::collect_files(env.folder());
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

/// A before-request Hook returning a Secret placeholder header sends the
/// resolved value to its bound domain (using the Label's `secrets.placeholders`
/// binding over the Run's), later Hooks see only the placeholder and cannot
/// read or overwrite the resolved value, and the value leaks into no reply,
/// log, Run trace, Dataset or file in the test folder (ADRs 0067, 0092, 0104).
///
/// Covers: story:4-111, setting:secrets.placeholders
#[test]
fn a_before_request_hook_secret_placeholder_reaches_bound_domain_and_later_hooks_cannot_read_or_overwrite_it()
 {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 690).unwrap();
    let mut canaries = Canaries::new(env.seed());
    let label_secret = canaries
        .plant_through(&proving_ground, SecretKind::HeaderValue)
        .unwrap()
        .value()
        .to_owned();
    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |command| {
        command
            .env(HOOK_SECRET_ENV, &label_secret)
            .env(HOOK_RUN_SECRET_ENV, "gf-fake-run-fallback-secret-value")
            .env(HOOK_OTHER_SECRET_ENV, "gf-fake-later-hook-secret-value");
    });

    let target_url = proving_ground.url(HOOK_ENDPOINT_HOST, HOOK_RECORD_PATH);
    let mut hook_contexts = Vec::new();
    let mut replies = Vec::new();
    let finished = crawl_from(
        &mut engine,
        &bound_secret_crawl_params(&proving_ground, &target_url),
        &mut |_, params| {
            replies.push(params.clone());
            if let Some(hook) = params.get("hook").and_then(Value::as_str) {
                hook_contexts.push((hook.to_owned(), params.clone()));
                return answer_bound_secret_hook(hook);
            }
            json!({ "result": { "records": [{ "dataset": "default", "data": { "ok": true } }] } })
        },
    );
    replies.push(finished);
    let outcome_list = outcomes(&mut engine, "hook-secret-bound");
    let (rest, stderr) = engine.finish_with_stderr();
    replies.extend(rest);

    assert_eq!(
        outcome_list,
        vec![(target_url, json!("succeeded"), Value::Null)]
    );

    // Later Hooks see ONLY the placeholder, never the resolved secret value.
    let inspect_ctx = hook_contexts
        .iter()
        .find(|(name, _)| name == "inspect_and_overwrite")
        .map(|(_, ctx)| ctx)
        .expect("second before_request Hook must run");
    assert_eq!(
        inspect_ctx["secret_headers"]["Authorization"]["placeholder"],
        json!("api_token")
    );
    assert!(
        inspect_ctx["crawl_request"]["headers"]
            .as_object()
            .is_none_or(|headers| !headers.contains_key("Authorization")),
        "resolved Authorization must not appear in Hook crawl_request.headers: {inspect_ctx}"
    );
    let after_ctx = hook_contexts
        .iter()
        .find(|(name, _)| name == "after_look")
        .map(|(_, ctx)| ctx)
        .expect("after_response Hook must run");
    assert_eq!(
        after_ctx["secret_headers"]["Authorization"]["placeholder"],
        json!("api_token")
    );

    // Proving ground saw the exact Label-bound canary in Authorization (never
    // the Run's fallback or the second Hook's overwrite attempt).
    let sightings = canaries.sightings(&proving_ground).unwrap();
    assert!(
        !sightings.is_empty()
            && sightings.iter().all(|s| {
                s.placement == Placement::Planted
                    && s.host == HOOK_ENDPOINT_HOST
                    && s.part == "header:authorization"
            }),
        "expected planted canary in Authorization on {HOOK_ENDPOINT_HOST}, got {sightings:?}"
    );

    assert_no_secret_leaks(&canaries, &env, &replies, &stderr);
}

/// A cross-domain redirect of a request carrying a before-request Hook's
/// Secret placeholder header fails with `secret_domain_not_allowed` before
/// reaching the second host, whose connection record shows zero requests and
/// zero secret values, while a redirect inside the bound domain and an
/// anonymous Label's redirect without the secret both succeed (ADRs 0092,
/// 0104).
///
/// Covers: story:4-111, error:secret_domain_not_allowed
#[rstest::rstest]
#[case::http("http")]
#[case::browser("browser")]
fn a_before_request_hook_secret_placeholder_is_dropped_on_cross_domain_redirect(
    #[case] tier: &str,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 691).unwrap();
    let mut canaries = Canaries::new(env.seed());
    let secret_value = canaries
        .plant_through(&proving_ground, SecretKind::HeaderValue)
        .unwrap()
        .value()
        .to_owned();
    let cache = (tier == "browser")
        .then(|| browser_cache(&env).expect("Playwright's Chrome for Testing is installed"));
    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |command| {
        command.env(HOOK_SECRET_ENV, &secret_value);
        if let Some(cache) = &cache {
            command.env(BROWSERS_PATH_VARIABLE, cache);
        }
    });

    let cross_domain_redirect =
        redirect_url(&proving_ground, 302, HOOK_ELSEWHERE_HOST, HOOK_RECORD_PATH);
    let same_domain_redirect =
        redirect_url(&proving_ground, 307, HOOK_ENDPOINT_HOST, HOOK_RECORD_PATH);
    let anon_redirect = redirect_url(&proving_ground, 302, HOOK_ELSEWHERE_HOST, PATH);
    let run_id = format!("hook-secret-redirect-{tier}");

    crawl_from(
        &mut engine,
        &json!({
            "run_id": run_id,
            "seeds": [
                { "url": cross_domain_redirect, "label": "authed" },
                { "url": same_domain_redirect, "label": "authed" },
                { "url": anon_redirect, "label": "anon" },
            ],
            "labels": {
                "authed": {
                    "settings": {
                        "secrets": {
                            "placeholders": {
                                "api_token": {
                                    "reference": format!("env:{HOOK_SECRET_ENV}"),
                                    "domains": [HOOK_BOUND_DOMAIN],
                                }
                            }
                        }
                    }
                },
                "anon": {}
            },
            "settings": hook_settings(&proving_ground, tier, &json!({})),
            "hooks": [
                { "name": "sign", "stage": "before_request", "labels": ["authed"] },
            ],
        }),
        &mut |_, params| {
            if params.get("hook").is_some() {
                return json!({
                    "result": {
                        "secret_headers": {
                            "Authorization": {
                                "form": "value",
                                "placeholder": "api_token",
                                "prefix": "Bearer ",
                            }
                        }
                    }
                });
            }
            json!({ "result": { "records": [] } })
        },
    );

    let read = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    let (_, stderr) = engine.finish_with_stderr();

    let by_url: Map<String, Value> = read["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("{read}\n{stderr}"))
        .iter()
        .map(|entry| {
            (
                entry["request"]["url"].as_str().unwrap().to_owned(),
                entry.clone(),
            )
        })
        .collect();

    let cross = &by_url[&cross_domain_redirect];
    assert_eq!(cross["kind"], json!("failed"), "{cross}\n{stderr}");
    assert_eq!(
        cross["error"]["code"],
        json!("secret_domain_not_allowed"),
        "{cross}\n{stderr}"
    );

    let same = &by_url[&same_domain_redirect];
    assert_eq!(same["kind"], json!("succeeded"), "{same}\n{stderr}");

    let anon = &by_url[&anon_redirect];
    assert_eq!(anon["kind"], json!("succeeded"), "{anon}\n{stderr}");

    // Second host received ZERO requests for the authenticated redirect's target
    // and ZERO secret sightings.
    let elsewhere_secret_hits = proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|req| req.host == HOOK_ELSEWHERE_HOST && req.target == HOOK_RECORD_PATH)
        .count();
    assert_eq!(
        elsewhere_secret_hits, 0,
        "elsewhere.test must receive no request for the secret-bearing redirect"
    );

    let sightings = canaries.sightings(&proving_ground).unwrap();
    assert!(
        !sightings.is_empty()
            && sightings
                .iter()
                .all(|s| { s.placement == Placement::Planted && s.host == HOOK_ENDPOINT_HOST }),
        "secret canary must only appear on {HOOK_ENDPOINT_HOST}, got {sightings:?}"
    );
}

fn sign_api_token_hook(params: &Value) -> Value {
    if params.get("hook").is_some() {
        return json!({
            "result": {
                "secret_headers": {
                    "Authorization": {
                        "form": "value",
                        "placeholder": "api_token",
                        "prefix": "Bearer ",
                    }
                }
            }
        });
    }
    json!({ "result": { "records": [] } })
}

/// Concurrent multi-Label browser crawls keep each Label's pooled browser
/// Session `secrets.placeholders` strictly isolated: an anonymous Label never
/// inherits an authenticated Label's placeholder bindings even when both
/// Labels open pooled browser Sessions concurrently (ADRs 0092 and 0093).
///
/// Covers: story:4-111, setting:secrets.placeholders
#[test]
fn concurrent_multi_label_browser_sessions_isolate_secrets_placeholders() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 693).unwrap();
    let mut canaries = Canaries::new(env.seed());
    let secret_value = canaries
        .plant_through(&proving_ground, SecretKind::HeaderValue)
        .unwrap()
        .value()
        .to_owned();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let mut engine = attached_with(&env, Some(Duration::from_secs(90)), |command| {
        command
            .env(HOOK_SECRET_ENV, &secret_value)
            .env(BROWSERS_PATH_VARIABLE, &cache);
    });

    let authed_urls = [
        proving_ground.url(HOOK_ENDPOINT_HOST, "/api/record?label=authed-1"),
        proving_ground.url(HOOK_ENDPOINT_HOST, "/api/record?label=authed-2"),
    ];
    let anon_urls = [
        proving_ground.url(HOOK_ENDPOINT_HOST, "/api/record?label=anon-1"),
        proving_ground.url(HOOK_ENDPOINT_HOST, "/api/record?label=anon-2"),
    ];
    let mut crawl_settings = hook_settings(&proving_ground, "browser", &json!({}));
    crawl_settings["crawl"]["handler"] = json!({ "concurrency": 4 });
    crawl_settings["politeness"] = json!({ "domain": { "delay": 0, "concurrency": 4 } });

    crawl_from(
        &mut engine,
        &json!({
            "run_id": "hook-multi-label-isolation",
            "seeds": [
                { "url": anon_urls[0], "label": "anon" },
                { "url": authed_urls[0], "label": "authed" },
                { "url": anon_urls[1], "label": "anon" },
                { "url": authed_urls[1], "label": "authed" },
            ],
            "labels": {
                "authed": {
                    "settings": {
                        "secrets": {
                            "placeholders": {
                                "api_token": {
                                    "reference": format!("env:{HOOK_SECRET_ENV}"),
                                    "domains": [HOOK_BOUND_DOMAIN],
                                }
                            }
                        }
                    }
                },
                "anon": {}
            },
            "settings": crawl_settings,
            "hooks": [
                { "name": "sign", "stage": "before_request" },
            ],
        }),
        &mut |_, params| sign_api_token_hook(params),
    );

    let read = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": "hook-multi-label-isolation" }),
        &mut |_| None,
    );
    let (_, stderr) = engine.finish_with_stderr();

    let by_url: Map<String, Value> = read["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("{read}\n{stderr}"))
        .iter()
        .map(|entry| {
            (
                entry["request"]["url"].as_str().unwrap().to_owned(),
                entry.clone(),
            )
        })
        .collect();

    for url in &authed_urls {
        let entry = &by_url[url];
        assert_eq!(entry["kind"], json!("succeeded"), "{entry}\n{stderr}");
    }
    for url in &anon_urls {
        let entry = &by_url[url];
        assert_eq!(entry["kind"], json!("failed"), "{entry}\n{stderr}");
        assert_eq!(
            entry["error"]["code"],
            json!("secret_unbound"),
            "anonymous Label must never inherit authed Label secrets.placeholders: {entry}\n{stderr}"
        );
    }
}

/// A single `before_request` Hook returning two case-insensitively equal keys
/// in `secret_headers` fails the attempt with `invalid_params` instead of
/// silently dropping one key (ADR 0092).
///
/// Covers: story:4-111
#[test]
fn single_before_request_hook_duplicate_secret_headers_fails_with_invalid_params() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 694).unwrap();
    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |command| {
        command.env(HOOK_SECRET_ENV, "gf-fake-dup-secret-value");
    });
    let target_url = proving_ground.url(HOOK_ENDPOINT_HOST, HOOK_RECORD_PATH);

    crawl_from(
        &mut engine,
        &json!({
            "run_id": "hook-dup-secret-header",
            "seeds": [{ "url": target_url, "label": "authed" }],
            "labels": { "authed": {} },
            "settings": hook_settings(
                &proving_ground,
                "http",
                &json!({
                    "api_token": {
                        "reference": format!("env:{HOOK_SECRET_ENV}"),
                        "domains": [HOOK_BOUND_DOMAIN],
                    }
                }),
            ),
            "hooks": [{ "name": "dup", "stage": "before_request" }],
        }),
        &mut |_, params| {
            if params.get("hook").is_some() {
                return json!({
                    "result": {
                        "secret_headers": {
                            "Authorization": {
                                "form": "value",
                                "placeholder": "api_token",
                                "prefix": "Bearer ",
                            },
                            "authorization": {
                                "form": "value",
                                "placeholder": "api_token",
                                "prefix": "Token ",
                            },
                        }
                    }
                });
            }
            json!({ "result": { "records": [] } })
        },
    );

    let read = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": "hook-dup-secret-header" }),
        &mut |_| None,
    );
    let (_, stderr) = engine.finish_with_stderr();
    let outcome = &read["result"]["outcomes"][0];
    assert_eq!(outcome["kind"], json!("failed"), "{outcome}\n{stderr}");
    assert_eq!(
        outcome["error"]["code"],
        json!("invalid_params"),
        "{outcome}\n{stderr}"
    );
}
