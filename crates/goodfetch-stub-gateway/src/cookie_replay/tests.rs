use std::collections::BTreeMap;

use rstest::rstest;
use serde_json::{Value, json};

use super::{
    CookieReplayPolicy, RefusalReason, StateFileDomains, extract_domains_from_state_file_text,
    state_file_paths_from_params,
};

fn no_files() -> StateFileDomains {
    BTreeMap::new()
}

fn state_files(
    entries: impl IntoIterator<Item = (&'static str, Vec<&'static str>)>,
) -> StateFileDomains {
    entries
        .into_iter()
        .map(|(path, domains)| {
            (
                path.to_owned(),
                domains.into_iter().map(str::to_owned).collect(),
            )
        })
        .collect()
}

fn sample_policy() -> CookieReplayPolicy {
    CookieReplayPolicy::from_json_str(
        &json!({
            "verified_domains": ["owned.example"],
            "authorized_domains": ["partner.example"],
            "revoked_domains": ["revoked.example"],
            "saved_identity_domains": {
                "owned-account": ["owned.example"],
                "thirdparty-account": ["thirdparty.example"],
            },
        })
        .to_string(),
    )
    .expect("sample policy parses")
}

#[rstest]
#[case::cookie_header(
    json!({
        "kind": "cookie_header",
        "header": "sid=123",
        "domain": "thirdparty.example",
    }),
    "cookie_header",
    "thirdparty.example"
)]
#[case::storage_state(
    json!({
        "kind": "state_file",
        "path": "/tmp/state.json",
        "format": "storage_state",
        "domains": ["thirdparty.example"],
    }),
    "storage_state",
    "thirdparty.example"
)]
#[case::session_export(
    json!({
        "kind": "state_file",
        "path": "/tmp/export.age",
        "format": "session_export",
        "key": "env:EXPORT_KEY",
    }),
    "session_export",
    "<undeclared>"
)]
#[case::saved_identity(
    json!({
        "kind": "saved_identity",
        "name": "unknown-login",
    }),
    "saved_identity",
    "saved_identity:unknown-login"
)]
fn default_deny_refuses_unverified_cookie_header_state_file_and_saved_identity(
    #[case] source: Value,
    #[case] expected_source_kind: &str,
    #[case] expected_domain: &str,
) {
    let policy = CookieReplayPolicy::default_deny();

    let err = policy
        .check_start(
            &json!({
                "settings": {
                    "session": {
                        "source": source,
                    }
                }
            }),
            &no_files(),
        )
        .unwrap_err();

    assert_eq!(err.reason, RefusalReason::DomainUnverified);
    assert_eq!(err.source_kind, expected_source_kind);
    assert_eq!(err.domain, expected_domain);
}

#[test]
fn verified_and_authorized_domains_admitted_while_smuggled_file_cookies_refused() {
    let policy = sample_policy();

    let owned = policy
        .check_start(
            &json!({
                "settings": {
                    "session": {
                        "source": {
                            "kind": "cookie_header",
                            "header": "sid=ok",
                            "domain": "app.owned.example",
                        }
                    }
                }
            }),
            &no_files(),
        )
        .expect("verified subdomain is admitted");
    assert!(!owned.personal_browser_host);
    assert_eq!(owned.domains, vec!["app.owned.example"]);

    let authorized = policy
        .check_start(
            &json!({
                "settings": {
                    "session": {
                        "source": {
                            "kind": "state_file",
                            "path": "/tmp/partner.json",
                            "format": "storage_state",
                            "domains": ["partner.example"],
                        }
                    }
                }
            }),
            &state_files([("/tmp/partner.json", vec!["partner.example"])]),
        )
        .expect("authorized domain is admitted");
    assert_eq!(authorized.domains, vec!["partner.example"]);

    // Smuggling an unverified cookie inside a storageState file that claims a
    // verified domain in `domains` is still refused.
    let smuggled = policy
        .check_start(
            &json!({
                "settings": {
                    "session": {
                        "source": {
                            "kind": "state_file",
                            "path": "/tmp/mixed.json",
                            "format": "storage_state",
                            "domains": ["owned.example"],
                        }
                    }
                }
            }),
            &state_files([(
                "/tmp/mixed.json",
                vec!["owned.example", "thirdparty.example"],
            )]),
        )
        .unwrap_err();
    assert_eq!(smuggled.reason, RefusalReason::DomainUnverified);
    assert_eq!(smuggled.domain, "thirdparty.example");
}

#[test]
fn personal_browser_host_admits_unverified_local_browser_without_cloud_upload() {
    let policy = CookieReplayPolicy::default_deny();

    let personal = policy
        .check_start(
            &json!({
                "settings": {
                    "browser": {
                        "host": {
                            "address": "127.0.0.1:9444",
                            "mode": "personal",
                        }
                    },
                    "session": {
                        "source": {
                            "kind": "running_browser",
                            "browser": "chrome",
                            "domains": ["thirdparty.example"],
                        }
                    }
                }
            }),
            &no_files(),
        )
        .expect("personal Browser host admits local browser without domain verification");
    assert!(personal.personal_browser_host);
    assert_eq!(personal.domains, Vec::<String>::new());

    // Hosted (Cloud) Browser host is NOT personal and remains default-deny.
    let hosted = policy
        .check_start(
            &json!({
                "settings": {
                    "browser": {
                        "host": {
                            "address": "127.0.0.1:9444",
                            "mode": "hosted",
                        }
                    },
                    "session": {
                        "source": {
                            "kind": "running_browser",
                            "browser": "chrome",
                            "domains": ["thirdparty.example"],
                        }
                    }
                }
            }),
            &no_files(),
        )
        .unwrap_err();
    assert_eq!(hosted.reason, RefusalReason::DomainUnverified);
}

#[test]
fn revocation_kill_switch_overrides_verification_and_reports_active_sessions() {
    let mut policy = sample_policy();
    let tracked = policy
        .check_start(
            &json!({
                "settings": {
                    "session": {
                        "source": {
                            "kind": "cookie_header",
                            "header": "sid=ok",
                            "domain": "sub.owned.example",
                        }
                    }
                }
            }),
            &no_files(),
        )
        .unwrap();
    policy.record_run("run-1".to_owned(), tracked);
    policy.record_session(
        "sess-1".to_owned(),
        "run-1".to_owned(),
        vec!["sub.owned.example".to_owned()],
    );

    let impact = policy
        .revoke_domain("owned.example", "target revocation")
        .expect("revocation succeeds");
    assert_eq!(impact.domain, "owned.example");
    assert_eq!(
        impact.sessions,
        vec![("sess-1".to_owned(), "run-1".to_owned())]
    );
    assert_eq!(impact.runs, vec!["run-1".to_owned()]);

    let refused = policy
        .check_start(
            &json!({
                "settings": {
                    "session": {
                        "source": {
                            "kind": "cookie_header",
                            "header": "sid=new",
                            "domain": "sub.owned.example",
                        }
                    }
                }
            }),
            &no_files(),
        )
        .unwrap_err();
    assert_eq!(refused.reason, RefusalReason::DomainRevoked);
    assert_eq!(refused.domain, "sub.owned.example");
}

#[rstest]
#[case::exact_verified_domain("owned.example", Some("owned.example"))]
#[case::nested_subdomain("a.b.owned.example", Some("a.b.owned.example"))]
#[case::uppercase_and_surrounding_dots(".App.Owned.Example.", Some("app.owned.example"))]
#[case::suffix_collision_refused("notowned.example", None)]
#[case::wildcard_refused("*", None)]
#[case::backslash_at_smuggle_refused(r"thirdparty.example\@owned.example", None)]
#[case::userinfo_at_refused("user@owned.example", None)]
#[case::backslash_label_refused(r"a\b.owned.example", None)]
fn cookie_replay_policy_matches_subdomains_normalizes_and_rejects_invalid_domains(
    #[case] raw_domain: &str,
    #[case] expected_admitted: Option<&str>,
) {
    let policy = sample_policy();
    let result = policy.check_start(
        &json!({
            "settings": {
                "session": {
                    "source": {
                        "kind": "cookie_header",
                        "header": "sid=ok",
                        "domain": raw_domain,
                    }
                }
            }
        }),
        &no_files(),
    );

    if let Some(normalized) = expected_admitted {
        let tracked = result.expect("verified domain or subdomain is admitted");
        assert_eq!(tracked.domains, vec![normalized]);
    } else {
        let err = result.unwrap_err();
        assert_eq!(err.reason, RefusalReason::DomainUnverified);
    }
}

#[rstest]
#[case::wildcard("*")]
#[case::backslash_at(r"thirdparty.example\@verified.example")]
#[case::userinfo_at("user@verified.example")]
#[case::backslash_label(r"a\b.example")]
fn policy_json_rejects_invalid_domains(#[case] invalid_domain: &str) {
    let parsed = CookieReplayPolicy::from_json_str(
        &json!({
            "verified_domains": [invalid_domain],
        })
        .to_string(),
    );

    assert!(parsed.is_err(), "expected invalid domain rejection");
}

#[test]
fn state_file_extraction_reads_cookies_and_origins_from_storage_state() {
    let extracted = extract_domains_from_state_file_text(
        &json!({
            "cookies": [{ "name": "sid", "value": "x", "domain": ".shop.example", "path": "/" }],
            "origins": [{ "origin": "https://account.shop.example:8443", "localStorage": [] }],
        })
        .to_string(),
    )
    .expect("domains extracted");

    assert_eq!(extracted, vec![".shop.example", "account.shop.example"]);
}

#[test]
fn state_file_extraction_handles_uppercase_scheme_and_backslash_authority_smuggling() {
    let extracted = extract_domains_from_state_file_text(
        &json!({
            "cookies": [],
            "origins": [
                { "origin": "HTTPS://Account.Thirdparty.Example:8443/app", "localStorage": [] },
                { "origin": r"https://thirdparty.example\@verified.example/", "localStorage": [] },
            ],
        })
        .to_string(),
    )
    .expect("uppercase and backslash-smuggled origins extracted");

    assert_eq!(
        extracted,
        vec!["account.thirdparty.example", "thirdparty.example"]
    );
}

#[test]
fn settings_resolution_covers_project_settings_override_and_session_pool_sources_in_dotted_forms() {
    let policy = sample_policy();

    // Unverified session.source inside project.settings is refused when settings omits it.
    let from_project = policy
        .check_start(
            &json!({
                "project": {
                    "path": "/tmp/goodfetch.toml",
                    "settings": {
                        "session": {
                            "source": {
                                "kind": "cookie_header",
                                "header": "sid=proj",
                                "domain": "thirdparty.example",
                            }
                        }
                    }
                }
            }),
            &no_files(),
        )
        .unwrap_err();
    assert_eq!(from_project.reason, RefusalReason::DomainUnverified);
    assert_eq!(from_project.domain, "thirdparty.example");

    // settings overrides project.settings: personal in project overridden by hosted in settings.
    let override_hosted = policy
        .check_start(
            &json!({
                "project": {
                    "path": "/tmp/goodfetch.toml",
                    "settings": {
                        "browser.host": {
                            "address": "127.0.0.1:9444",
                            "mode": "personal",
                        }
                    }
                },
                "settings": {
                    "browser": {
                        "host": {
                            "address": "127.0.0.1:9444",
                            "mode": "hosted",
                        }
                    },
                    "session.source": {
                        "kind": "running_browser",
                        "browser": "chrome",
                        "domains": ["thirdparty.example"],
                    }
                }
            }),
            &no_files(),
        )
        .unwrap_err();
    assert_eq!(override_hosted.reason, RefusalReason::DomainUnverified);
}

#[test]
fn session_pool_sources_in_dotted_forms_and_multiple_state_files_are_inspected() {
    let policy = sample_policy();

    // Mixed dotted + nested session.pool.sources is inspected.
    let mixed_pool = policy
        .check_start(
            &json!({
                "settings": {
                    "session.pool": {
                        "sources": [
                            { "kind": "cookie_header", "header": "sid=ok", "domain": "owned.example" },
                            { "kind": "cookie_header", "header": "sid=bad", "domain": "thirdparty.example" },
                        ]
                    }
                }
            }),
            &no_files(),
        )
        .unwrap_err();
    assert_eq!(mixed_pool.reason, RefusalReason::DomainUnverified);
    assert_eq!(mixed_pool.domain, "thirdparty.example");

    // Nested session.pool.sources inside project.settings is inspected.
    let nested_pool = policy
        .check_start(
            &json!({
                "project": {
                    "path": "/tmp/goodfetch.toml",
                    "settings": {
                        "session": {
                            "pool.sources": [
                                { "kind": "saved_identity", "name": "thirdparty-account" }
                            ]
                        }
                    }
                }
            }),
            &no_files(),
        )
        .unwrap_err();
    assert_eq!(nested_pool.reason, RefusalReason::DomainUnverified);
    assert_eq!(nested_pool.domain, "thirdparty.example");

    // Multiple state_file paths across session.pool.sources + recipe.start are all extracted & checked.
    let pool_params = json!({
        "settings": {
            "session": {
                "pool": {
                    "sources": [
                        { "kind": "state_file", "path": "/tmp/first.json", "format": "storage_state", "domains": ["owned.example"] },
                        { "kind": "state_file", "path": "/tmp/second.json", "format": "storage_state", "domains": ["partner.example"] },
                    ]
                }
            }
        }
    });
    assert_eq!(
        state_file_paths_from_params("recipe.start", &pool_params),
        vec!["/tmp/first.json".to_owned(), "/tmp/second.json".to_owned()]
    );
    assert_eq!(
        state_file_paths_from_params("catalog_run.start", &pool_params),
        vec!["/tmp/first.json".to_owned(), "/tmp/second.json".to_owned()]
    );
    let second_smuggled = policy
        .check_start(
            &pool_params,
            &state_files([
                ("/tmp/first.json", vec!["owned.example"]),
                (
                    "/tmp/second.json",
                    vec!["partner.example", "thirdparty.example"],
                ),
            ]),
        )
        .unwrap_err();
    assert_eq!(second_smuggled.reason, RefusalReason::DomainUnverified);
    assert_eq!(second_smuggled.domain, "thirdparty.example");
}

#[test]
fn revocation_persists_run_state_and_session_routing_across_new_session() {
    let mut policy = sample_policy();
    let tracked = policy
        .check_start(
            &json!({
                "settings": {
                    "session": {
                        "source": {
                            "kind": "cookie_header",
                            "header": "sid=ok",
                            "domain": "sub.owned.example",
                        }
                    }
                }
            }),
            &no_files(),
        )
        .unwrap();
    policy.record_run("run-revoked".to_owned(), tracked);
    policy.record_session(
        "sess-revoked".to_owned(),
        "run-revoked".to_owned(),
        vec!["sub.owned.example".to_owned()],
    );

    let impact = policy
        .revoke_domain("owned.example", "target revocation")
        .unwrap();
    assert_eq!(impact.runs, vec!["run-revoked".to_owned()]);
    assert_eq!(
        impact.sessions,
        vec![("sess-revoked".to_owned(), "run-revoked".to_owned())]
    );

    // Session-to-run routing remains intact after revocation so follow-up calls
    // like `session.pages` reach the owning engine and audits keep `run_id`.
    assert_eq!(policy.run_of_session("sess-revoked"), Some("run-revoked"));

    // Calling run.new_session on the revoked run fails closed even with `source: null`
    // or a different verified domain.
    let no_source = policy
        .check_new_session(
            "run-revoked",
            &json!({ "run_id": "run-revoked" }),
            &no_files(),
        )
        .unwrap_err();
    assert_eq!(no_source.reason, RefusalReason::DomainRevoked);

    let null_source = policy
        .check_new_session(
            "run-revoked",
            &json!({ "run_id": "run-revoked", "source": null }),
            &no_files(),
        )
        .unwrap_err();
    assert_eq!(null_source.reason, RefusalReason::DomainRevoked);

    let other_verified = policy
        .check_new_session(
            "run-revoked",
            &json!({
                "run_id": "run-revoked",
                "source": { "kind": "cookie_header", "header": "sid=p", "domain": "partner.example" }
            }),
            &no_files(),
        )
        .unwrap_err();
    assert_eq!(other_verified.reason, RefusalReason::DomainRevoked);

    // Calling run.start with the revoked run_id also fails closed.
    let restart = policy
        .check_start(&json!({ "run_id": "run-revoked" }), &no_files())
        .unwrap_err();
    assert_eq!(restart.reason, RefusalReason::DomainRevoked);

    // Calling run.resume and run.new_page on the revoked run fail closed too.
    let resumed = policy
        .check_resume(
            "run-revoked",
            &json!({ "run_id": "run-revoked" }),
            &no_files(),
        )
        .unwrap_err();
    assert_eq!(resumed.reason, RefusalReason::DomainRevoked);
    assert_eq!(resumed.domain, "owned.example");

    let new_page = policy.check_new_page("run-revoked").unwrap_err();
    assert_eq!(new_page.reason, RefusalReason::DomainRevoked);
    assert_eq!(new_page.domain, "owned.example");

    // Closing a session keeps its session_id -> run_id routing intact.
    policy.record_session("sess-open".to_owned(), "run-2".to_owned(), Vec::new());
    policy.mark_session_closed("sess-open");
    assert_eq!(policy.run_of_session("sess-open"), Some("run-2"));
}

#[test]
fn revoking_domain_added_via_new_session_on_anonymous_run_revokes_owning_run() {
    let mut policy = sample_policy();
    let anonymous = policy.check_start(&json!({}), &no_files()).unwrap();
    policy.record_run("run-anon".to_owned(), anonymous);

    let session_domains = policy
        .check_new_session(
            "run-anon",
            &json!({
                "run_id": "run-anon",
                "source": {
                    "kind": "cookie_header",
                    "header": "sid=ok",
                    "domain": "sub.owned.example",
                }
            }),
            &no_files(),
        )
        .unwrap();
    policy.record_session(
        "sess-auth".to_owned(),
        "run-anon".to_owned(),
        session_domains,
    );

    let impact = policy
        .revoke_domain("owned.example", "target revocation")
        .unwrap();
    assert_eq!(
        impact.sessions,
        vec![("sess-auth".to_owned(), "run-anon".to_owned())]
    );
    assert_eq!(impact.runs, vec!["run-anon".to_owned()]);

    let resumed = policy
        .check_resume("run-anon", &json!({ "run_id": "run-anon" }), &no_files())
        .unwrap_err();
    assert_eq!(resumed.reason, RefusalReason::DomainRevoked);
    assert_eq!(resumed.domain, "owned.example");
}

#[test]
fn revoking_domain_added_via_default_session_update_revokes_owning_run() {
    let mut policy = sample_policy();
    let anonymous = policy.check_start(&json!({}), &no_files()).unwrap();
    policy.record_run("run-default".to_owned(), anonymous);
    policy.record_default_session(
        "sess-default".to_owned(),
        "run-default".to_owned(),
        Vec::new(),
    );
    policy.record_default_session(
        "sess-default".to_owned(),
        "run-default".to_owned(),
        vec!["owned.example".to_owned()],
    );

    let impact = policy
        .revoke_domain("owned.example", "target revocation")
        .unwrap();
    assert_eq!(
        impact.sessions,
        vec![("sess-default".to_owned(), "run-default".to_owned())]
    );
    assert_eq!(impact.runs, vec!["run-default".to_owned()]);

    let resumed = policy
        .check_resume(
            "run-default",
            &json!({ "run_id": "run-default" }),
            &no_files(),
        )
        .unwrap_err();
    assert_eq!(resumed.reason, RefusalReason::DomainRevoked);
    assert_eq!(resumed.domain, "owned.example");
}

#[test]
fn add_cookies_rejects_personal_session_bypass_dual_domain_url_smuggling_and_revoked_sessions() {
    let mut policy = sample_policy();
    // Personal Browser host run/session MUST NOT bypass check_add_cookies.
    let personal_run = policy
        .check_start(
            &json!({
                "settings": {
                    "browser": {
                        "host": { "address": "127.0.0.1:9444", "mode": "personal" }
                    }
                }
            }),
            &no_files(),
        )
        .unwrap();
    policy.record_run("run-personal".to_owned(), personal_run);
    policy.record_session(
        "sess-personal".to_owned(),
        "run-personal".to_owned(),
        Vec::new(),
    );

    let personal_bypass = policy
        .check_add_cookies(
            "sess-personal",
            &json!({
                "session_id": "sess-personal",
                "cookies": [{ "name": "sid", "value": "x", "domain": "thirdparty.example", "path": "/" }],
            }),
        )
        .unwrap_err();
    assert_eq!(personal_bypass.reason, RefusalReason::DomainUnverified);
    assert_eq!(personal_bypass.domain, "thirdparty.example");

    // Both `domain` and `url` present: unverified `url` is still caught even when `domain` is verified.
    let dual_smuggle = policy
        .check_add_cookies(
            "sess-personal",
            &json!({
                "session_id": "sess-personal",
                "cookies": [{
                    "name": "sid",
                    "value": "x",
                    "domain": "owned.example",
                    "url": "https://thirdparty.example/",
                    "path": "/",
                }],
            }),
        )
        .unwrap_err();
    assert_eq!(dual_smuggle.reason, RefusalReason::DomainUnverified);
    assert_eq!(dual_smuggle.domain, "thirdparty.example");

    // Backslash authority smuggling and uppercase HTTPS scheme in cookie `url` are refused.
    let backslash = policy
        .check_add_cookies(
            "sess-personal",
            &json!({
                "session_id": "sess-personal",
                "cookies": [{ "name": "sid", "value": "x", "url": r"https://thirdparty.example\@owned.example/" }],
            }),
        )
        .unwrap_err();
    assert_eq!(backslash.reason, RefusalReason::DomainUnverified);
    assert_eq!(backslash.domain, "thirdparty.example");

    let upper_https = policy
        .check_add_cookies(
            "sess-personal",
            &json!({
                "session_id": "sess-personal",
                "cookies": [{ "name": "sid", "value": "x", "url": "HTTPS://thirdparty.example/" }],
            }),
        )
        .unwrap_err();
    assert_eq!(upper_https.reason, RefusalReason::DomainUnverified);
    assert_eq!(upper_https.domain, "thirdparty.example");

    // Revoked session and revoked owning run are rejected even for a different verified domain.
    let tracked = policy
        .check_start(
            &json!({
                "settings": {
                    "session": {
                        "source": { "kind": "cookie_header", "header": "sid=1", "domain": "owned.example" }
                    }
                }
            }),
            &no_files(),
        )
        .unwrap();
    policy.record_run("run-auth".to_owned(), tracked);
    policy.record_session(
        "sess-auth".to_owned(),
        "run-auth".to_owned(),
        vec!["owned.example".to_owned()],
    );
    policy.revoke_domain("owned.example", "revoked").unwrap();

    let revoked_sess = policy
        .check_add_cookies(
            "sess-auth",
            &json!({
                "session_id": "sess-auth",
                "cookies": [{ "name": "sid", "value": "x", "domain": "partner.example", "path": "/" }],
            }),
        )
        .unwrap_err();
    assert_eq!(revoked_sess.reason, RefusalReason::DomainRevoked);
    assert_eq!(revoked_sess.domain, "owned.example");
}

#[test]
fn save_identity_and_toctou_commit_checks_refuse_unverified_empty_and_midflight_revoked() {
    let mut policy = sample_policy();
    let tracked = policy
        .check_start(
            &json!({
                "settings": {
                    "session": {
                        "source": { "kind": "cookie_header", "header": "sid=ok", "domain": "owned.example" }
                    }
                }
            }),
            &no_files(),
        )
        .unwrap();
    policy.record_run("run-1".to_owned(), tracked.clone());
    policy.record_session(
        "sess-1".to_owned(),
        "run-1".to_owned(),
        vec!["owned.example".to_owned()],
    );

    // Pre-save rejects unverified live cookies returned by session.cookies.
    let pre_err = policy
        .check_save_identity_precheck(
            "sess-1",
            Some(&["owned.example".to_owned(), "thirdparty.example".to_owned()]),
        )
        .unwrap_err();
    assert_eq!(pre_err.reason, RefusalReason::DomainUnverified);
    assert_eq!(pre_err.domain, "thirdparty.example");

    // Post-save rejects empty domains (fail closed) and unverified localStorage origins.
    let empty_err = policy
        .check_saved_identity_commit(Some("sess-1"), &[])
        .unwrap_err();
    assert_eq!(empty_err.reason, RefusalReason::DomainUnverified);
    assert_eq!(empty_err.domain, "<undeclared>");

    let ls_err = policy
        .check_saved_identity_commit(
            Some("sess-1"),
            &["owned.example".to_owned(), "thirdparty.example".to_owned()],
        )
        .unwrap_err();
    assert_eq!(ls_err.reason, RefusalReason::DomainUnverified);
    assert_eq!(ls_err.domain, "thirdparty.example");

    // Verified domains pass pre-save and post-save until revoked mid-flight.
    let verified = policy
        .check_saved_identity_commit(Some("sess-1"), &[".owned.example".to_owned()])
        .unwrap();
    assert_eq!(verified, vec!["owned.example".to_owned()]);

    // Simulate mid-flight revocation between pre-check and commit.
    policy.revoke_domain("owned.example", "midflight").unwrap();

    let run_commit = policy
        .check_run_commit("run-2", "run_start", &tracked)
        .unwrap_err();
    assert_eq!(run_commit.reason, RefusalReason::DomainRevoked);

    let sess_commit = policy
        .check_session_commit("run-1", "run_session_source", &["owned.example".to_owned()])
        .unwrap_err();
    assert_eq!(sess_commit.reason, RefusalReason::DomainRevoked);

    let cookies_commit = policy
        .check_add_cookies_commit("sess-1", &["partner.example".to_owned()])
        .unwrap_err();
    assert_eq!(cookies_commit.reason, RefusalReason::DomainRevoked);

    let save_commit = policy
        .check_saved_identity_commit(Some("sess-1"), &["partner.example".to_owned()])
        .unwrap_err();
    assert_eq!(save_commit.reason, RefusalReason::DomainRevoked);
}
