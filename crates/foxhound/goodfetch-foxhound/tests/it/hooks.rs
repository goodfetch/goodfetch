//! Hooks in code at the request and page stages (ADR 0104), on Foxhound's
//! executable against the Proving ground and Chrome for Testing: on the
//! `browser` tier, each stage's Hooks run in the order the crawl declared
//! them, before request and before navigation before the site sees the
//! request, after response and after navigation once it answered, and page
//! ready just before the handler.

use std::path::Path;
use std::time::Duration;

use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, Canaries, Output, Placement, ProvingGround, SecretKind, TestEnv,
    browser_cache, chrome_for_testing_files,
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

fn record_hook_page_ref(params: &Value, refs: &mut Vec<(String, String, String)>) {
    assert!(
        params.get("page_id").is_none(),
        "crawl_hook.handle must carry `page`, never top-level `page_id`: {params}"
    );
    let stage = params["stage"].as_str().unwrap_or_default();
    if stage == "before_request" {
        assert!(
            params.get("page").is_none(),
            "before_request must not carry `page`: {params}"
        );
        return;
    }
    let page_id = params["page"]["page_id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing page.page_id on {stage}: {params}"))
        .to_owned();
    let session_id = params["page"]["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing page.session_id on {stage}: {params}"))
        .to_owned();
    assert!(!page_id.is_empty(), "empty page.page_id on {stage}");
    assert!(!session_id.is_empty(), "empty page.session_id on {stage}");
    refs.push((stage.to_owned(), page_id, session_id));
}

fn extract_handler_page_ref(params: &Value) -> (String, String) {
    let page_id = params["page_id"].as_str().unwrap_or_default().to_owned();
    let session_id = params["session"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(!page_id.is_empty(), "handler must carry non-empty page_id");
    assert!(
        !session_id.is_empty(),
        "handler must carry non-empty session.id"
    );
    (page_id, session_id)
}

/// A request on a forced `browser` tier goes through a Hook at each of the
/// five request and page stages, two at before request, in the order
/// declared, each seeing the site as its stage says: the request not yet
/// sent before request and before navigation, answered from after
/// response on; then the handler, once.
///
/// Covers: `story:3-168`
#[test]
fn a_browser_requests_hooks_run_at_each_stage_in_order_around_its_navigation() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let hook = |name: &str, stage: &str| json!({ "name": name, "stage": stage });

    let mut seen = Vec::new();
    let mut hook_page_refs = Vec::new();
    let mut handler_page_ref = None;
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
                record_hook_page_ref(params, &mut hook_page_refs);
                seen.push((params["stage"].clone(), params["hook"].clone(), sent));
            } else {
                handler_page_ref = Some(extract_handler_page_ref(params));
                seen.push((json!("handler"), Value::Null, sent));
            }
            json!({ "result": {} })
        },
    );
    let ended = outcomes(&mut engine, "hooks-browser");
    assert!(engine.finished());

    let (handler_page_id, handler_session_id) =
        handler_page_ref.expect("handler ran and recorded page_id and session.id");
    let expected_refs: Vec<_> = [
        "before_navigation",
        "after_response",
        "after_navigation",
        "page_ready",
    ]
    .into_iter()
    .map(|stage| {
        (
            stage.to_owned(),
            handler_page_id.clone(),
            handler_session_id.clone(),
        )
    })
    .collect();
    assert_eq!(hook_page_refs, expected_refs);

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
            "handle_statuses": [401, 404, 409],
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
                    },
                    "X-Api-Key": {
                        "form": "value",
                        "placeholder": "api_token",
                    }
                }
            }
        }),
        "inspect_and_overwrite" => json!({
            "result": {
                "headers": {
                    "X-Api-Key": "plain-overwrite-attempt",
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

fn assert_no_secret_leaks(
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

/// A before-request Hook returning a Secret placeholder header sends the
/// resolved value to its bound domain (using the Label's `secrets.placeholders`
/// binding over the Run's), later Hooks see only the placeholder and cannot
/// read or overwrite the resolved value, and the value leaks into no reply,
/// log, Run trace, Dataset or file in the test folder (ADRs 0067, 0092, 0104).
///
/// Covers: `story:4-111`, `setting:secrets.placeholders`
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
        &mut |inside, params| {
            replies.push(params.clone());
            if let Some(hook) = params.get("hook").and_then(Value::as_str) {
                hook_contexts.push((hook.to_owned(), params.clone()));
                return answer_bound_secret_hook(hook);
            }
            inside.push(params, "default", json!({ "ok": true }));
            json!({ "result": {} })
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

    // Proving ground saw the exact Label-bound canary in Authorization and
    // X-Api-Key (never the Run's fallback or the second Hook's overwrite
    // attempts).
    let sightings = canaries.sightings(&proving_ground).unwrap();
    assert!(
        !sightings.is_empty()
            && sightings
                .iter()
                .any(|s| s.part == "header:authorization" && s.placement == Placement::Planted)
            && sightings.iter().any(|s| s.part == "header:x-api-key")
            && sightings.iter().all(|s| {
                s.host == HOOK_ENDPOINT_HOST
                    && matches!(s.part.as_str(), "header:authorization" | "header:x-api-key")
            }),
        "expected canary in Authorization and X-Api-Key on {HOOK_ENDPOINT_HOST}, got {sightings:?}"
    );

    assert_no_secret_leaks(&canaries, &env, None, &replies, &stderr);
}

/// A cross-domain redirect of a request carrying a before-request Hook's
/// Secret placeholder header fails with `secret_domain_not_allowed` before
/// reaching the second host, whose connection record shows zero requests and
/// zero secret values, while a redirect inside the bound domain and an
/// anonymous Label's redirect without the secret both succeed (ADRs 0092,
/// 0104).
///
/// Covers: `story:4-111`, `error:secret_domain_not_allowed`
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
                            "X-Api-Key": {
                                "form": "value",
                                "placeholder": "api_token",
                                "prefix": "Bearer ",
                            }
                        }
                    }
                });
            }
            json!({ "result": {} })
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
                .all(|s| s.host == HOOK_ENDPOINT_HOST && s.part == "header:x-api-key"),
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
    json!({ "result": {} })
}

/// Concurrent multi-Label browser crawls keep each Label's pooled browser
/// Session `secrets.placeholders` strictly isolated: an anonymous Label never
/// inherits an authenticated Label's placeholder bindings even when both
/// Labels open pooled browser Sessions concurrently (ADRs 0092 and 0093).
///
/// Covers: `story:4-111`, `setting:secrets.placeholders`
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
/// Covers: `story:4-111`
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
            json!({ "result": {} })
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

fn bearer_placeholder(placeholder: &str, prefix: Option<&str>) -> Value {
    let mut header = json!({ "form": "value", "placeholder": placeholder });
    if let Some(prefix) = prefix {
        header["prefix"] = json!(prefix);
    }
    json!({ "Authorization": header })
}

fn bearer_crawl_settings(proving_ground: &ProvingGround, tier: &str) -> Value {
    hook_settings(
        proving_ground,
        tier,
        &json!({
            "api_token": {
                "reference": format!("env:{HOOK_SECRET_ENV}"),
                "domains": [HOOK_BOUND_DOMAIN],
            }
        }),
    )
}

fn secret_audit_domains(engine: &mut goodfetch_test_client::Attached, run_id: &str) -> Vec<String> {
    let audit = engine.call("audit-export", "audit.export", &json!({}), &mut |_| None);
    audit["result"]["entries"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter(|entry| {
                    entry["kind"] == json!("secret_reference_used")
                        && entry["run_id"] == json!(run_id)
                        && entry["details"]["placeholder"] == json!("api_token")
                })
                .filter_map(|entry| entry["details"]["domain"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

struct BearerCrawlObserved {
    replies: Vec<Value>,
    route_headers: Vec<Value>,
    hook_plain_headers: Vec<Value>,
}

fn send_reply(engine: &mut goodfetch_test_client::Attached, id: &Value, result: &Value) {
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    }));
}

fn drive_bearer_crawl(
    engine: &mut goodfetch_test_client::Attached,
    params: &Value,
    tier: &str,
    seed_url: &str,
    enqueued_url: &str,
) -> BearerCrawlObserved {
    let mut start_params = params.clone();
    start_params["settings"]["crawl"]["handler"] = json!({ "concurrency": 1 });
    let run_id = start_params["run_id"].as_str().unwrap().to_owned();
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": start_params,
    }));
    let mut replies = Vec::new();
    let mut route_headers: Vec<Value> = Vec::new();
    let mut hook_plain_headers: Vec<Value> = Vec::new();
    let mut routed_sessions: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut call_seq = 0u32;
    loop {
        let message = engine
            .next()
            .expect("the engine closed before the Run ended");
        replies.push(message.clone());
        match message["method"].as_str() {
            Some("crawl_hook.handle") => {
                let hook = message["params"]["hook"].as_str().unwrap_or_default();
                hook_plain_headers.push(message["params"]["crawl_request"]["headers"].clone());
                let result = if hook == "attach_bearer" {
                    json!({ "secret_headers": bearer_placeholder("api_token", None) })
                } else {
                    json!({})
                };
                send_reply(engine, &message["id"], &result);
            }
            Some("route.handle") => {
                route_headers.push(message["params"]["request"]["headers"].clone());
                call_seq += 1;
                let req_id = format!("route-cont-{call_seq}");
                let cont = engine.call(
                    &req_id,
                    "route.continue",
                    &json!({ "route_id": message["params"]["route_id"] }),
                    &mut |_| None,
                );
                replies.push(cont);
                send_reply(engine, &message["id"], &json!({}));
            }
            Some("crawl_request.handle") => {
                let req_url = message["params"]["crawl_request"]["url"]
                    .as_str()
                    .unwrap_or_default();
                if tier == "browser"
                    && let Some(session_id) = message["params"]["session"]["id"].as_str()
                    && routed_sessions.insert(session_id.to_owned())
                {
                    call_seq += 1;
                    let req_id = format!("session-route-{call_seq}");
                    let routed = engine.call(
                        &req_id,
                        "session.route",
                        &json!({ "session_id": session_id, "pattern": "**/*" }),
                        &mut |_| None,
                    );
                    replies.push(routed);
                }
                if req_url == seed_url {
                    call_seq += 1;
                    let req_id = format!("enq-{call_seq}");
                    let enq = engine.call(
                        &req_id,
                        "crawl_request.enqueue",
                        &json!({
                            "run_id": run_id,
                            "crawl_request_id": message["params"]["crawl_request"]["id"],
                            "lease_epoch": message["params"]["lease_epoch"],
                            "url": enqueued_url,
                            "label": "enqueued",
                            "secret_headers": bearer_placeholder("api_token", Some("Bearer ")),
                        }),
                        &mut |_| None,
                    );
                    assert_eq!(enq["result"]["kind"], json!("added"), "{enq}");
                    replies.push(enq);
                }
                send_reply(engine, &message["id"], &json!({}));
            }
            _ if message["id"] == "start" => {
                assert_eq!(message["result"]["run_id"], json!(run_id), "{message}");
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "finish",
                    "method": "run.finish",
                    "params": { "run_id": run_id },
                }));
            }
            _ if message["id"] == "finish" => {
                assert_eq!(
                    message["result"]["lifecycle"],
                    json!("finished"),
                    "{message}"
                );
                break;
            }
            _ => {}
        }
    }
    BearerCrawlObserved {
        replies,
        route_headers,
        hook_plain_headers,
    }
}

/// A Secret-placeholder `Authorization` Bearer header from an enqueue and from
/// a `before_request` Hook reaches the Proving ground's API, stays kept across
/// a same-origin redirect, is dropped across a cross-origin redirect even when
/// the target is outside the binding's domains (drop wins over
/// `secret_domain_not_allowed`), never appears in any Hook's view, route's
/// view, reply, log or file on disk, and resolves once per Run (ADRs 0092,
/// 0104, 0118).
///
/// Covers: `story:5-139`, `setting:secrets.placeholders`
#[rstest::rstest]
#[case::http("http")]
#[case::browser("browser")]
fn bearer_placeholder_from_enqueue_and_hook_reaches_api_drops_cross_origin_and_never_leaks(
    #[case] tier: &str,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 776).unwrap();
    let mut canaries = Canaries::new(env.seed());
    let secret_value = canaries
        .plant_through(&proving_ground, SecretKind::HeaderValue)
        .unwrap()
        .value()
        .to_owned();
    let cache = (tier == "browser")
        .then(|| browser_cache(&env).expect("Playwright's Chrome for Testing is installed"));
    let mut engine = attached_with(&env, Some(Duration::from_secs(90)), |command| {
        command.env(HOOK_SECRET_ENV, &secret_value);
        if let Some(cache) = &cache {
            command.env(BROWSERS_PATH_VARIABLE, cache);
        }
    });

    let seed_url = proving_ground.url(HOOK_ENDPOINT_HOST, "/api/record?from=seed");
    let enqueued_url = proving_ground.url(HOOK_ENDPOINT_HOST, "/api/record?from=enqueue");
    let hook_url = proving_ground.url(HOOK_ENDPOINT_HOST, "/api/record?from=hook");
    let cross_origin_url = redirect_url(
        &proving_ground,
        302,
        HOOK_ELSEWHERE_HOST,
        "/api/record?from=cross",
    );
    let same_origin_url = redirect_url(
        &proving_ground,
        302,
        HOOK_ENDPOINT_HOST,
        "/api/record?from=same",
    );
    let run_id = format!("bearer-token-{tier}");

    let params = json!({
        "run_id": run_id,
        "seeds": [
            { "url": seed_url, "label": "enqueued", "secret_headers": bearer_placeholder("api_token", Some("Bearer ")) },
            { "url": hook_url, "label": "hooked" },
            { "url": cross_origin_url, "label": "enqueued", "secret_headers": bearer_placeholder("api_token", Some("Bearer ")) },
            { "url": same_origin_url, "label": "enqueued", "secret_headers": bearer_placeholder("api_token", Some("Bearer ")) },
        ],
        "labels": { "enqueued": {}, "hooked": {} },
        "settings": bearer_crawl_settings(&proving_ground, tier),
        "hooks": [
            { "name": "attach_bearer", "stage": "before_request", "labels": ["hooked"] },
            { "name": "observe_before", "stage": "before_request" },
            { "name": "observe_after", "stage": "after_response" },
        ],
    });

    let mut observed = drive_bearer_crawl(&mut engine, &params, tier, &seed_url, &enqueued_url);
    let outcome_list = outcomes(&mut engine, &run_id);
    let audit_domains = secret_audit_domains(&mut engine, &run_id);
    let (rest, stderr) = engine.finish_with_stderr();
    observed.replies.extend(rest);

    assert_eq!(outcome_list.len(), 5, "{outcome_list:?}\n{stderr}");
    for (url, kind, err) in &outcome_list {
        assert_eq!(*kind, json!("succeeded"), "url={url} err={err}\n{stderr}");
    }
    assert!(
        !audit_domains.is_empty()
            && audit_domains
                .iter()
                .all(|domain| domain == HOOK_ENDPOINT_HOST),
        "secret_reference_used Audit entries must only record bound host {HOOK_ENDPOINT_HOST}, got {audit_domains:?}"
    );

    let expected_bearer = format!("Bearer {secret_value}");
    for (path, expected) in [
        ("/api/record?from=seed", Some(expected_bearer.as_str())),
        ("/api/record?from=enqueue", Some(expected_bearer.as_str())),
        ("/api/record?from=hook", Some(secret_value.as_str())),
        ("/api/record?from=same", Some(expected_bearer.as_str())),
    ] {
        let reqs = requests_for(&proving_ground, HOOK_ENDPOINT_HOST, path);
        assert_eq!(reqs.len(), 1, "{path}");
        assert_eq!(reqs[0].header("authorization"), expected, "{path}");
    }
    let cross_reqs = requests_for(
        &proving_ground,
        HOOK_ELSEWHERE_HOST,
        "/api/record?from=cross",
    );
    assert_eq!(
        cross_reqs.len(),
        1,
        "cross-origin redirect target must be reached"
    );
    assert_eq!(
        cross_reqs[0].header("authorization"),
        None,
        "Authorization must be absent after cross-origin redirect"
    );
    for headers in observed
        .hook_plain_headers
        .iter()
        .chain(&observed.route_headers)
    {
        assert!(
            headers
                .as_object()
                .is_none_or(|map| !map.keys().any(|k| k.eq_ignore_ascii_case("authorization"))),
            "Authorization must never appear in a Hook's or route's view: {headers}"
        );
    }
    let sightings = canaries.sightings(&proving_ground).unwrap();
    assert!(
        !sightings.is_empty()
            && sightings
                .iter()
                .all(|s| s.placement == Placement::Planted && s.host == HOOK_ENDPOINT_HOST),
        "secret canary must only appear on {HOOK_ENDPOINT_HOST}, got {sightings:?}"
    );
    let excluded = cache.as_deref().map(chrome_for_testing_files);
    assert_no_secret_leaks(
        &canaries,
        &env,
        excluded.as_deref(),
        &observed.replies,
        &stderr,
    );
}

/// Literal `Authorization` fails with `header_forbidden` on seeds, enqueues
/// and `before_request` Hooks (wrapped in `hook_failed` for Hooks), forbidden
/// non-`Authorization` headers and invalid `Authorization` forms fail in
/// `secret_headers` too, and a same-origin hop outside the binding's domains
/// raises `secret_domain_not_allowed` without sending a request (ADRs 0033,
/// 0092, 0104).
///
/// Covers: `story:5-139`, `error:header_forbidden`, `error:secret_domain_not_allowed`
#[rstest::rstest]
#[case::http("http")]
#[case::browser("browser")]
fn literal_authorization_and_same_origin_unbound_domain_are_refused(#[case] tier: &str) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 777).unwrap();
    let cache = (tier == "browser")
        .then(|| browser_cache(&env).expect("Playwright's Chrome for Testing is installed"));
    let mut engine = attached_with(&env, Some(Duration::from_secs(90)), |command| {
        command.env(HOOK_SECRET_ENV, "gf-fake-bearer-refused-secret");
        if let Some(cache) = &cache {
            command.env(BROWSERS_PATH_VARIABLE, cache);
        }
    });

    let allowed_url = proving_ground.url(HOOK_ENDPOINT_HOST, "/api/record?ok=1");
    let unbound_url = proving_ground.url(HOOK_ELSEWHERE_HOST, "/api/record?unbound=1");
    let literal_hook_url = proving_ground.url(HOOK_ENDPOINT_HOST, "/api/record?literal_hook=1");

    // 1. Literal Authorization, non-Authorization forbidden secret header, and
    //    invalid Authorization secret_header forms fail crawl.start with header_forbidden.
    for bad_seed in [
        json!({ "url": allowed_url, "label": "a", "headers": { "Authorization": "Bearer literal" } }),
        json!({ "url": allowed_url, "label": "a", "secret_headers": { "Cookie": { "form": "value", "placeholder": "api_token" } } }),
        json!({ "url": allowed_url, "label": "a", "secret_headers": { "Authorization": { "form": "basic", "username": "u", "placeholder": "api_token" } } }),
        json!({ "url": allowed_url, "label": "a", "secret_headers": { "Authorization": { "form": "value", "placeholder": "api_token", "prefix": "Bearer extra " } } }),
    ] {
        let reply = engine.call(
            "bad-seed",
            "crawl.start",
            &json!({
                "run_id": format!("bad-seed-{tier}"),
                "seeds": [bad_seed],
                "labels": { "a": {} },
                "settings": bearer_crawl_settings(&proving_ground, tier),
            }),
            &mut |_| None,
        );
        assert_eq!(
            reply["error"]["data"]["code"],
            json!("header_forbidden"),
            "bad seed must fail with header_forbidden: {reply}"
        );
    }

    // 2. Same-origin hop outside binding's domains raises secret_domain_not_allowed,
    //    literal Authorization from a before_request Hook fails with hook_failed
    //    wrapping header_forbidden, and literal Authorization on enqueue fails
    //    with header_forbidden.
    let run_id = format!("bearer-refused-{tier}");
    let mut enqueue_literal_code = Value::Null;
    let params = json!({
        "run_id": run_id,
        "seeds": [
            { "url": allowed_url, "label": "plain" },
            { "url": unbound_url, "label": "plain", "secret_headers": bearer_placeholder("api_token", Some("Bearer ")) },
            { "url": literal_hook_url, "label": "bad_hook" },
        ],
        "labels": { "plain": {}, "bad_hook": {} },
        "settings": bearer_crawl_settings(&proving_ground, tier),
        "hooks": [{ "name": "literal_auth", "stage": "before_request", "labels": ["bad_hook"] }],
    });
    crawl_from(&mut engine, &params, &mut |inside, msg| {
        if msg.get("hook").is_some() {
            return json!({ "result": { "headers": { "Authorization": "Bearer hardcoded" } } });
        }
        let enq = inside.call(
            "crawl_request.enqueue",
            &json!({
                "run_id": run_id,
                "crawl_request_id": msg["crawl_request"]["id"],
                "lease_epoch": msg["lease_epoch"],
                "url": proving_ground.url(HOOK_ENDPOINT_HOST, "/api/record?enq_bad=1"),
                "label": "plain",
                "headers": { "Authorization": "Bearer literal" },
            }),
        );
        enqueue_literal_code = enq["error"]["data"]["code"].clone();
        json!({ "result": {} })
    });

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

    assert_eq!(enqueue_literal_code, json!("header_forbidden"));
    assert_eq!(by_url[&allowed_url]["kind"], json!("succeeded"));
    assert_eq!(by_url[&unbound_url]["kind"], json!("failed"));
    assert_eq!(
        by_url[&unbound_url]["error"]["code"],
        json!("secret_domain_not_allowed")
    );
    assert_eq!(by_url[&literal_hook_url]["kind"], json!("failed"));
    assert_eq!(
        by_url[&literal_hook_url]["error"]["code"],
        json!("hook_failed")
    );
    assert_eq!(
        by_url[&literal_hook_url]["error"]["details"]["wrapped_code"],
        json!("header_forbidden")
    );
    assert!(
        requests_for(
            &proving_ground,
            HOOK_ELSEWHERE_HOST,
            "/api/record?unbound=1"
        )
        .is_empty(),
        "unbound same-origin hop must never reach the host"
    );
}

const ROUTE_EDGE_HOST: &str = "fetch-edge.test";

struct RouteOwnFetchUrls {
    arm: String,
    cookie: String,
    method: String,
    body: String,
    literal_auth: String,
    placeholder_auth: String,
    rewrite_oos: String,
    rewrite_robots: String,
    rewrite_ok: String,
    oos_target: String,
    robots_target: String,
    allowed_target: String,
}

impl RouteOwnFetchUrls {
    fn new(proving_ground: &ProvingGround) -> Self {
        Self {
            arm: proving_ground.url(ROUTE_EDGE_HOST, "/arm"),
            cookie: proving_ground.url(ROUTE_EDGE_HOST, "/case/cookie"),
            method: proving_ground.url(ROUTE_EDGE_HOST, "/case/method"),
            body: proving_ground.url(ROUTE_EDGE_HOST, "/case/body"),
            literal_auth: proving_ground.url(ROUTE_EDGE_HOST, "/case/literal-auth"),
            placeholder_auth: proving_ground.url(ROUTE_EDGE_HOST, "/case/placeholder-auth"),
            rewrite_oos: proving_ground.url(ROUTE_EDGE_HOST, "/case/rewrite-oos"),
            rewrite_robots: proving_ground.url(ROUTE_EDGE_HOST, "/case/rewrite-robots"),
            rewrite_ok: proving_ground.url(ROUTE_EDGE_HOST, "/case/rewrite-ok"),
            oos_target: proving_ground.url(HOOK_ELSEWHERE_HOST, "/rewritten-out-of-scope"),
            robots_target: proving_ground.url(ROUTE_EDGE_HOST, "/private/disallowed"),
            allowed_target: proving_ground.url(ROUTE_EDGE_HOST, "/rewritten-allowed"),
        }
    }

    fn override_for(&self, req_url: &str, route_id: &Value) -> Value {
        if req_url == self.cookie {
            json!({ "route_id": route_id, "headers": { "cookie": "injected=1" } })
        } else if req_url == self.method {
            json!({ "route_id": route_id, "method": "POST" })
        } else if req_url == self.body {
            json!({ "route_id": route_id, "post_data": "aGVsbG8=" })
        } else if req_url == self.literal_auth {
            json!({ "route_id": route_id, "headers": { "authorization": "Bearer literal" } })
        } else if req_url == self.placeholder_auth {
            json!({
                "route_id": route_id,
                "secret_headers": bearer_placeholder("api_token", Some("Bearer ")),
            })
        } else if req_url == self.rewrite_oos {
            json!({ "route_id": route_id, "url": self.oos_target })
        } else if req_url == self.rewrite_robots {
            json!({ "route_id": route_id, "url": self.robots_target })
        } else if req_url == self.rewrite_ok {
            json!({ "route_id": route_id, "url": self.allowed_target })
        } else {
            json!({ "route_id": route_id })
        }
    }

    fn enqueued(&self) -> [&str; 8] {
        [
            &self.cookie,
            &self.method,
            &self.body,
            &self.literal_auth,
            &self.placeholder_auth,
            &self.rewrite_oos,
            &self.rewrite_robots,
            &self.rewrite_ok,
        ]
    }
}

fn drive_route_own_fetch_crawl(
    engine: &mut goodfetch_test_client::Attached,
    run_id: &str,
    urls: &RouteOwnFetchUrls,
    settings: &Value,
) -> std::collections::BTreeMap<String, Value> {
    let params = json!({
        "run_id": run_id,
        "seeds": [{ "url": urls.arm, "label": "item" }],
        "labels": { "item": {} },
        "settings": settings,
    });
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": params,
    }));

    let mut route_errors = std::collections::BTreeMap::new();
    let mut pending_route_cont: std::collections::BTreeMap<String, (String, Value)> =
        std::collections::BTreeMap::new();
    let mut pending_enq = 0usize;
    let mut arm_reply_id: Option<Value> = None;
    let mut armed = false;
    let mut call_seq = 0u32;
    let mut finished = false;
    loop {
        let Some(message) = engine.next() else {
            assert!(finished, "the engine closed before the Run ended");
            break;
        };
        match message["method"].as_str() {
            Some("route.handle") => {
                let req_url = message["params"]["request"]["url"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let override_params = urls.override_for(&req_url, &message["params"]["route_id"]);
                call_seq += 1;
                let call_id = format!("route-cont-{call_seq}");
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": call_id,
                    "method": "route.continue",
                    "params": override_params,
                }));
                pending_route_cont.insert(call_id, (req_url, message["id"].clone()));
            }
            Some("crawl_request.handle") => {
                let req_url = message["params"]["crawl_request"]["url"]
                    .as_str()
                    .unwrap_or_default();
                if req_url == urls.arm && !armed {
                    armed = true;
                    call_seq += 1;
                    // `session.route` is a long-lived subscription whose JSON-RPC
                    // answer only arrives when the session closes; arm it now and
                    // enqueue the cases immediately without blocking on its reply.
                    engine.send(&json!({
                        "jsonrpc": "2.0",
                        "id": format!("session-route-{call_seq}"),
                        "method": "session.route",
                        "params": {
                            "session_id": format!("{run_id}.session-1"),
                            "url": { "kind": "glob", "pattern": "**/*" },
                        },
                    }));
                    let crawl_request_id = message["params"]["crawl_request"]["id"].clone();
                    let lease_epoch = message["params"]["lease_epoch"].clone();
                    for target in urls.enqueued() {
                        call_seq += 1;
                        pending_enq += 1;
                        engine.send(&json!({
                            "jsonrpc": "2.0",
                            "id": format!("enq-{call_seq}"),
                            "method": "crawl_request.enqueue",
                            "params": {
                                "run_id": run_id,
                                "crawl_request_id": crawl_request_id,
                                "lease_epoch": lease_epoch,
                                "url": target,
                                "label": "item",
                            },
                        }));
                    }
                    arm_reply_id = Some(message["id"].clone());
                } else {
                    send_reply(engine, &message["id"], &json!({}));
                }
            }
            _ if message["id"] == "start" => {
                assert_eq!(message["result"]["run_id"], json!(run_id), "{message}");
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "finish",
                    "method": "run.finish",
                    "params": { "run_id": run_id },
                }));
            }
            _ if message["id"] == "finish" => {
                assert_eq!(
                    message["result"]["lifecycle"],
                    json!("finished"),
                    "{message}"
                );
                finished = true;
                if pending_route_cont.is_empty() {
                    break;
                }
            }
            _ if message["id"]
                .as_str()
                .is_some_and(|id| pending_route_cont.contains_key(id)) =>
            {
                let id = message["id"].as_str().unwrap();
                let (req_url, handle_id) = pending_route_cont.remove(id).unwrap();
                if let Some(code) = message.pointer("/error/data/code") {
                    route_errors.insert(req_url, code.clone());
                }
                send_reply(engine, &handle_id, &json!({}));
                if finished && pending_route_cont.is_empty() {
                    break;
                }
            }
            _ if message["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("session-route-")) =>
            {
                assert!(
                    message.get("error").is_none(),
                    "session.route failed unexpectedly: {message}"
                );
            }
            _ if message["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("enq-")) =>
            {
                assert_eq!(message["result"]["kind"], json!("added"), "{message}");
                pending_enq -= 1;
                if pending_enq == 0
                    && let Some(handle_id) = arm_reply_id.take()
                {
                    send_reply(engine, &handle_id, &json!({}));
                }
            }
            _ => {}
        }
    }
    route_errors
}

fn await_collie_routed_goto(
    engine: &mut goodfetch_test_client::Attached,
    collie_target_url: &str,
) -> Value {
    let mut pending: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::new();
    let mut seq = 0u32;
    let mut goto: Option<Value> = None;
    loop {
        let Some(msg) = engine.next() else {
            return goto.expect("the engine closed before Collie page.goto answered");
        };
        if msg["method"] == "route.handle" {
            seq += 1;
            let call_id = format!("collie-route-cont-{seq}");
            engine.send(&json!({
                "jsonrpc": "2.0",
                "id": call_id,
                "method": "route.continue",
                "params": {
                    "route_id": msg["params"]["route_id"],
                    "url": collie_target_url,
                    "method": "POST",
                    "post_data": "aGVsbG8=",
                    "headers": {
                        "cookie": "collie=1",
                        "authorization": "Bearer collie-raw",
                    },
                },
            }));
            pending.insert(call_id, msg["id"].clone());
        } else if let Some(handle_id) = msg["id"].as_str().and_then(|id| pending.remove(id)) {
            assert!(
                msg.get("result").is_some(),
                "Collie route.continue failed: {msg}"
            );
            send_reply(engine, &handle_id, &json!({}));
            if pending.is_empty()
                && let Some(reply) = goto.take()
            {
                return reply;
            }
        } else if msg["id"] == "collie-goto" {
            if pending.is_empty() {
                return msg;
            }
            goto = Some(msg);
        }
    }
}

fn run_collie_route_positive_control(
    engine: &mut goodfetch_test_client::Attached,
    proving_ground: &ProvingGround,
) {
    let collie_run_id = "collie-own-page-777";
    let base_settings = hook_settings(proving_ground, "browser", &json!({}));
    let collie_settings = json!({
        "network": base_settings["network"],
        "egress": base_settings["egress"],
    });
    let started = engine.call(
        "collie-start",
        "run.start",
        &json!({ "run_id": collie_run_id, "settings": collie_settings }),
        &mut |_| None,
    );
    assert!(started.get("result").is_some(), "{started}");
    let session = engine.call(
        "collie-session",
        "run.new_session",
        &json!({ "run_id": collie_run_id }),
        &mut |_| None,
    );
    let collie_session_id = session["result"]["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{session}"))
        .to_owned();
    let page = engine.call(
        "collie-page",
        "session.new_page",
        &json!({ "session_id": collie_session_id }),
        &mut |_| None,
    );
    let collie_page_id = page["result"]["page_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{page}"))
        .to_owned();
    let collie_start_url = proving_ground.url(ROUTE_EDGE_HOST, "/collie-origin");
    let collie_target_url = proving_ground.url(HOOK_ELSEWHERE_HOST, "/collie-rewritten");
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "collie-route",
        "method": "page.route",
        "params": {
            "page_id": collie_page_id,
            "url": { "kind": "glob", "pattern": "**/collie-origin" },
        },
    }));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "collie-goto",
        "method": "page.goto",
        "params": { "page_id": collie_page_id, "url": collie_start_url },
    }));
    let goto = await_collie_routed_goto(engine, &collie_target_url);
    assert!(
        goto.get("result").is_some(),
        "Collie route override should succeed: {goto}"
    );
    let collie_finished = engine.call(
        "collie-finish",
        "run.finish",
        &json!({ "run_id": collie_run_id }),
        &mut |_| None,
    );
    assert!(collie_finished.get("result").is_some(), "{collie_finished}");
}

/// On a crawl request's own document fetch, a route is held to a Hook's rules:
/// setting `Cookie`, changing the method or body, or setting a literal
/// `Authorization` header fails the route with `page_value_invalid` and aborts
/// the request unsent, while a Secret-placeholder `Authorization` succeeds; a
/// rewritten URL is judged as a Hook's rewrite against scope, domain policy and
/// `robots.txt`; and the same route on a Collie program's own page keeps its
/// normal rules (ADR 0104, issue 777).
///
fn assert_route_own_fetch_outcomes(
    proving_ground: &ProvingGround,
    urls: &RouteOwnFetchUrls,
    route_errors: &std::collections::BTreeMap<String, Value>,
    by_url: &Map<String, Value>,
    secret_value: &str,
    stderr: &str,
) {
    for (case_url, label) in [
        (&urls.cookie, "cookie"),
        (&urls.method, "method"),
        (&urls.body, "body"),
        (&urls.literal_auth, "literal_auth"),
    ] {
        assert_eq!(
            route_errors.get(case_url),
            Some(&json!("page_value_invalid")),
            "route.continue must fail with page_value_invalid for {label}: {route_errors:?}\n{stderr}"
        );
        assert_eq!(by_url[case_url]["kind"], json!("failed"), "{label}");
        assert_eq!(
            by_url[case_url]["error"]["code"],
            json!("page_value_invalid"),
            "{label}"
        );
    }
    for aborted_path in [
        "/case/cookie",
        "/case/method",
        "/case/body",
        "/case/literal-auth",
    ] {
        assert!(
            requests_for(proving_ground, ROUTE_EDGE_HOST, aborted_path).is_empty(),
            "aborted request {aborted_path} must never reach the site"
        );
    }

    assert_eq!(by_url[&urls.placeholder_auth]["kind"], json!("succeeded"));
    let placeholder_reqs = requests_for(proving_ground, ROUTE_EDGE_HOST, "/case/placeholder-auth");
    assert_eq!(placeholder_reqs.len(), 1);
    assert_eq!(
        placeholder_reqs[0].header("authorization"),
        Some(format!("Bearer {secret_value}").as_str())
    );

    assert_eq!(by_url[&urls.rewrite_oos]["kind"], json!("skipped"));
    assert_eq!(by_url[&urls.rewrite_oos]["reason"], json!("out_of_scope"));
    assert_eq!(
        requests_for(
            proving_ground,
            HOOK_ELSEWHERE_HOST,
            "/rewritten-out-of-scope"
        ),
        [] as [goodfetch_test_support::ObservedRequest; 0]
    );

    assert_eq!(by_url[&urls.rewrite_robots]["kind"], json!("skipped"));
    assert_eq!(by_url[&urls.rewrite_robots]["reason"], json!("robots_txt"));
    assert_eq!(
        requests_for(proving_ground, ROUTE_EDGE_HOST, "/private/disallowed"),
        [] as [goodfetch_test_support::ObservedRequest; 0]
    );

    assert_eq!(by_url[&urls.rewrite_ok]["kind"], json!("succeeded"));
    assert_eq!(
        requests_for(proving_ground, ROUTE_EDGE_HOST, "/rewritten-allowed").len(),
        1
    );

    let collie_reqs = requests_for(proving_ground, HOOK_ELSEWHERE_HOST, "/collie-rewritten");
    assert_eq!(collie_reqs.len(), 1);
    assert_eq!(collie_reqs[0].method, "POST");
    assert_eq!(collie_reqs[0].header("cookie"), Some("collie=1"));
    assert_eq!(
        collie_reqs[0].header("authorization"),
        Some("Bearer collie-raw")
    );
}

/// Covers: `story:5-140`, `error:page_value_invalid`
#[test]
fn route_overrides_on_crawl_own_fetch_follow_hook_rules_while_collie_page_is_unchanged() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 7770).unwrap();
    let mut canaries = Canaries::new(env.seed());
    let secret_value = canaries
        .plant_through(&proving_ground, SecretKind::HeaderValue)
        .unwrap()
        .value()
        .to_owned();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let mut engine = attached_with(&env, Some(Duration::from_secs(120)), |command| {
        command.env(HOOK_SECRET_ENV, &secret_value);
        command.env(BROWSERS_PATH_VARIABLE, &cache);
    });

    let urls = RouteOwnFetchUrls::new(&proving_ground);
    let run_id = "route-own-fetch-777";
    let mut settings = hook_settings(
        &proving_ground,
        "browser",
        &json!({
            "api_token": {
                "reference": format!("env:{HOOK_SECRET_ENV}"),
                "domains": [ROUTE_EDGE_HOST],
            },
        }),
    );
    settings["session"] = json!({ "pool": { "max_size": 1 } });
    settings["crawl"]["handler"] = json!({ "concurrency": 1 });
    settings["crawl"]["scope"] = json!({ "strategy": "same_hostname" });
    settings["site_preferences"] = json!({ "respect_robots_txt": true });

    let route_errors = drive_route_own_fetch_crawl(&mut engine, run_id, &urls, &settings);
    let read = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    run_collie_route_positive_control(&mut engine, &proving_ground);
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

    assert_route_own_fetch_outcomes(
        &proving_ground,
        &urls,
        &route_errors,
        &by_url,
        &secret_value,
        &stderr,
    );
}

/// A `before_record_commit` Hook that stays silent past its Label's
/// `timeout.hook` receives `$/cancel` and is retried, committing only the
/// succeeding retry's record.
///
/// Covers: `story:3-169`
#[test]
fn a_before_record_commit_hook_past_its_timeout_cancels_and_retries() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |_| {});
    let target_url = proving_ground.url(HOST, PATH);

    let mut crawl_settings = hook_settings(&proving_ground, "http", &json!({}));
    crawl_settings["timeout"] = json!({ "hook": 5_000 });
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": {
            "run_id": "hook-timeout-169",
            "datasets": [{ "name": "default" }],
            "seeds": [{ "url": target_url, "label": "listing" }],
            "labels": {
                "listing": {
                    "settings": { "timeout": { "hook": 500 } }
                }
            },
            "settings": crawl_settings,
            "hooks": [{ "name": "stamp", "stage": "before_record_commit" }],
        },
    }));

    let (mut cancels, mut hook_attempts, mut push_count) = (0usize, 0u64, 0u32);
    loop {
        let message = engine
            .next()
            .expect("the engine closed before the Run ended");
        if message["id"] == json!("start") {
            assert!(message.get("result").is_some(), "{message}");
            engine.send(&json!({
                "jsonrpc": "2.0",
                "id": "finish",
                "method": "run.finish",
                "params": { "run_id": "hook-timeout-169" },
            }));
            continue;
        }
        if message["id"] == json!("finish") {
            assert!(message.get("result").is_some(), "{message}");
            break;
        }
        match message["method"].as_str() {
            Some("$/cancel") => {
                cancels += 1;
            }
            Some("crawl_request.handle") => {
                push_count += 1;
                let attempt = message["params"]["attempt"].clone();
                let pushed = engine.call(
                    &format!("push-{push_count}"),
                    "crawl_request.push",
                    &json!({
                        "run_id": message["params"]["run_id"],
                        "crawl_request_id": message["params"]["crawl_request"]["id"],
                        "lease_epoch": message["params"]["lease_epoch"],
                        "dataset": "default",
                        "records": [{ "attempt": attempt }],
                    }),
                    &mut |_| None,
                );
                assert!(pushed.get("result").is_some(), "push: {pushed}");
                send_reply(&mut engine, &message["id"], &json!({}));
            }
            Some("crawl_hook.handle") => {
                hook_attempts += 1;
                if hook_attempts == 1 {
                    // Stay silent past `timeout.hook` so the engine sends `$/cancel`.
                    continue;
                }
                send_reply(&mut engine, &message["id"], &json!({}));
            }
            _ => {}
        }
    }

    let ended = outcomes(&mut engine, "hook-timeout-169");
    let read = engine.call(
        "read",
        "dataset.page",
        &json!({ "run_id": "hook-timeout-169", "dataset": "default" }),
        &mut |_| None,
    );
    let (_, stderr) = engine.finish_with_stderr();
    let values: Vec<Value> = read["result"]["records"]
        .as_array()
        .unwrap_or_else(|| panic!("{read}\n{stderr}"))
        .iter()
        .map(|row| row["value"].clone())
        .collect();

    assert_eq!(
        (cancels, hook_attempts, ended, values),
        (
            1,
            2,
            vec![(target_url, json!("succeeded"), Value::Null)],
            vec![json!({ "attempt": 2 })],
        ),
        "{stderr}"
    );
    assert_hook_timeout_attempt_error(&env, "hook-timeout-169", 500, "before_record_commit");
}

fn assert_hook_timeout_attempt_error(env: &TestEnv, run_id: &str, limit_ms: u64, stage: &str) {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let db = rusqlite::Connection::open(
        goodfetch_test_client::HomeLayout::of(env.home()).run_file(run_id),
    )
    .unwrap();
    let mut stmt = db
        .prepare_cached("SELECT code, details FROM attempt_errors")
        .unwrap();
    let errors: Vec<(String, Value)> = stmt
        .query_map([], |row| {
            let code: String = row.get(0)?;
            let raw: String = row.get(1)?;
            Ok((code, serde_json::from_str(&raw).unwrap()))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(errors.len(), 1, "{errors:?}");
    let (code, details) = &errors[0];
    assert_eq!(code, "deadline_exceeded", "{errors:?}");
    assert_eq!(details["limit"]["key"], json!("timeout.hook"), "{details}");
    assert_eq!(details["limit"]["value"], json!(limit_ms), "{details}");
    assert_eq!(
        details["waited_for"],
        json!(format!("answer of a `{stage}` Hook")),
        "{details}"
    );
}

fn send_hook_failed(
    engine: &mut goodfetch_test_client::Attached,
    id: &Value,
    exception_message: &str,
) {
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32000,
            "message": "hook raised",
            "data": {
                "code": "hook_failed",
                "group": "handler",
                "retryable": true,
                "exception_type": "TypeError",
                "exception_message": exception_message,
            },
        },
    }));
}

fn drive_hook_fail_no_retry(
    engine: &mut goodfetch_test_client::Attached,
    proving_ground: &ProvingGround,
    target_url: &str,
) {
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start-no-retry",
        "method": "crawl.start",
        "params": {
            "run_id": "hook-fail-no-retry",
            "datasets": [{ "name": "default" }],
            "seeds": [{ "url": target_url, "label": "listing" }],
            "labels": { "listing": {} },
            "settings": hook_settings(proving_ground, "http", &json!({})),
            "hooks": [{ "name": "stamp", "stage": "before_record_commit" }],
        },
    }));
    let mut handle_attempts = 0u32;
    let mut hook_attempts = 0u32;
    loop {
        let message = engine
            .next()
            .expect("the engine closed before the Run ended");
        if message["id"] == json!("start-no-retry") {
            assert!(message.get("result").is_some(), "{message}");
            engine.send(&json!({
                "jsonrpc": "2.0",
                "id": "finish-no-retry",
                "method": "run.finish",
                "params": { "run_id": "hook-fail-no-retry" },
            }));
            continue;
        }
        if message["id"] == json!("finish-no-retry") {
            assert!(message.get("result").is_some(), "{message}");
            break;
        }
        match message["method"].as_str() {
            Some("crawl_request.handle") => {
                handle_attempts += 1;
                let pushed = engine.call(
                    &format!("push-no-retry-{handle_attempts}"),
                    "crawl_request.push",
                    &json!({
                        "run_id": message["params"]["run_id"],
                        "crawl_request_id": message["params"]["crawl_request"]["id"],
                        "lease_epoch": message["params"]["lease_epoch"],
                        "dataset": "default",
                        "records": [{ "attempt": handle_attempts }],
                    }),
                    &mut |_| None,
                );
                assert!(pushed.get("result").is_some(), "push: {pushed}");
                send_reply(engine, &message["id"], &json!({}));
            }
            Some("crawl_hook.handle") => {
                hook_attempts += 1;
                send_hook_failed(engine, &message["id"], "no price");
            }
            _ => {}
        }
    }
    let no_retry_outcomes = outcomes(engine, "hook-fail-no-retry");
    assert_eq!(
        (handle_attempts, hook_attempts, no_retry_outcomes),
        (
            1,
            1,
            vec![(target_url.to_owned(), json!("failed"), json!("hook_failed"))]
        )
    );
}

fn drive_hook_fail_with_rollback(
    engine: &mut goodfetch_test_client::Attached,
    proving_ground: &ProvingGround,
    target_url: &str,
    discarded_url: &str,
) {
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start-rollback",
        "method": "crawl.start",
        "params": {
            "run_id": "hook-fail-rollback",
            "datasets": [{ "name": "default" }],
            "seeds": [{ "url": target_url, "label": "listing" }],
            "labels": {
                "listing": {
                    "settings": { "crawl": { "retry": { "handler_failed": true } } }
                }
            },
            "settings": hook_settings(proving_ground, "http", &json!({})),
            "hooks": [{ "name": "stamp", "stage": "before_record_commit" }],
        },
    }));
    let mut seq = 0u32;
    loop {
        let message = engine
            .next()
            .expect("the engine closed before the Run ended");
        if message["id"] == json!("start-rollback") {
            assert!(message.get("result").is_some(), "{message}");
            engine.send(&json!({
                "jsonrpc": "2.0",
                "id": "finish-rollback",
                "method": "run.finish",
                "params": { "run_id": "hook-fail-rollback" },
            }));
            continue;
        }
        if message["id"] == json!("finish-rollback") {
            assert!(message.get("result").is_some(), "{message}");
            break;
        }
        match message["method"].as_str() {
            Some("crawl_request.handle") => {
                let attempt = message["params"]["attempt"].as_u64().unwrap();
                let run_id = &message["params"]["run_id"];
                let req_id = &message["params"]["crawl_request"]["id"];
                let epoch = &message["params"]["lease_epoch"];
                let calls = if attempt == 1 {
                    vec![
                        (
                            "crawl_request.push",
                            json!({ "run_id": run_id, "crawl_request_id": req_id, "lease_epoch": epoch, "dataset": "default", "records": [{ "pushed": 1 }] }),
                        ),
                        (
                            "crawl_request.enqueue",
                            json!({ "run_id": run_id, "crawl_request_id": req_id, "lease_epoch": epoch, "url": discarded_url, "label": "listing" }),
                        ),
                        (
                            "key_value_store.set",
                            json!({ "run_id": run_id, "key": "discarded", "value": 1, "attempt": { "crawl_request_id": req_id, "lease_epoch": epoch } }),
                        ),
                    ]
                } else {
                    vec![(
                        "crawl_request.push",
                        json!({ "run_id": run_id, "crawl_request_id": req_id, "lease_epoch": epoch, "dataset": "default", "records": [{ "attempt": attempt }] }),
                    )]
                };
                for (method, params) in calls {
                    seq += 1;
                    let reply =
                        engine.call(&format!("stage-{seq}"), method, &params, &mut |_| None);
                    assert!(reply.get("result").is_some(), "{method}: {reply}");
                }
                send_reply(engine, &message["id"], &json!({}));
            }
            Some("crawl_hook.handle") => {
                if message["params"]["attempt"].as_u64() == Some(1) {
                    send_hook_failed(engine, &message["id"], "rollback me");
                } else {
                    send_reply(engine, &message["id"], &json!({}));
                }
            }
            _ => {}
        }
    }
}

/// A `before_record_commit` Hook that raises fails with `hook_failed` (not
/// retried by default, retried under `crawl.retry.handler_failed = true`)
/// and rolls back everything staged by the failed attempt: pushed records,
/// enqueued URLs, and Key-value store writes.
///
/// Covers: `story:3-170`, `story:3-171`
#[test]
fn a_failed_before_record_commit_hook_rolls_back_staged_writes_and_respects_handler_failed_retry() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |_| {});
    let target_url = proving_ground.url(HOST, PATH);
    let discarded_url = proving_ground.url(HOST, "/catalog/2");

    drive_hook_fail_no_retry(&mut engine, &proving_ground, &target_url);
    drive_hook_fail_with_rollback(&mut engine, &proving_ground, &target_url, &discarded_url);

    let rollback_outcomes = outcomes(&mut engine, "hook-fail-rollback");
    let dataset = engine.call(
        "read-ds",
        "dataset.page",
        &json!({ "run_id": "hook-fail-rollback", "dataset": "default" }),
        &mut |_| None,
    );
    let kv = engine.call(
        "read-kv",
        "key_value_store.get",
        &json!({ "run_id": "hook-fail-rollback", "key": "discarded" }),
        &mut |_| None,
    );
    let (_, stderr) = engine.finish_with_stderr();
    let values: Vec<Value> = dataset["result"]["records"]
        .as_array()
        .unwrap_or_else(|| panic!("{dataset}\n{stderr}"))
        .iter()
        .map(|row| row["value"].clone())
        .collect();

    assert_eq!(
        (rollback_outcomes, values, kv["result"]["value"].clone()),
        (
            vec![(target_url, json!("succeeded"), Value::Null)],
            vec![json!({ "attempt": 2 })],
            Value::Null,
        ),
        "{stderr}"
    );
}
