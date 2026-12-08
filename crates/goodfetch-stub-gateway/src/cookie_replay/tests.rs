use serde_json::json;

use super::{
    CookieReplayPolicy, RefusalReason, domain_matches, extract_domains_from_state_file_text,
    normalize_domain,
};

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

#[test]
fn default_deny_refuses_unverified_cookie_header_state_file_and_saved_identity() {
    let policy = CookieReplayPolicy::default_deny();

    let cookie_err = policy
        .check_start(
            &json!({
                "settings": {
                    "session": {
                        "source": {
                            "kind": "cookie_header",
                            "header": "sid=123",
                            "domain": "thirdparty.example",
                        }
                    }
                }
            }),
            None,
        )
        .unwrap_err();
    assert_eq!(cookie_err.reason, RefusalReason::DomainUnverified);
    assert_eq!(cookie_err.domain, "thirdparty.example");

    let state_err = policy
        .check_start(
            &json!({
                "settings": {
                    "session": {
                        "source": {
                            "kind": "state_file",
                            "path": "/tmp/state.json",
                            "format": "storage_state",
                            "domains": ["thirdparty.example"],
                        }
                    }
                }
            }),
            None,
        )
        .unwrap_err();
    assert_eq!(state_err.reason, RefusalReason::DomainUnverified);
    assert_eq!(state_err.source_kind, "storage_state");

    let export_err = policy
        .check_start(
            &json!({
                "settings": {
                    "session": {
                        "source": {
                            "kind": "state_file",
                            "path": "/tmp/export.age",
                            "format": "session_export",
                            "key": "env:EXPORT_KEY",
                        }
                    }
                }
            }),
            None,
        )
        .unwrap_err();
    assert_eq!(export_err.reason, RefusalReason::DomainUnverified);
    assert_eq!(export_err.source_kind, "session_export");

    let saved_err = policy
        .check_start(
            &json!({
                "settings": {
                    "session": {
                        "source": {
                            "kind": "saved_identity",
                            "name": "unknown-login",
                        }
                    }
                }
            }),
            None,
        )
        .unwrap_err();
    assert_eq!(saved_err.reason, RefusalReason::DomainUnverified);
    assert_eq!(saved_err.source_kind, "saved_identity");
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
            None,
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
            Some(&["partner.example".to_owned()]),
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
            Some(&["owned.example".to_owned(), "thirdparty.example".to_owned()]),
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
            None,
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
            None,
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
            None,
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
            None,
        )
        .unwrap_err();
    assert_eq!(refused.reason, RefusalReason::DomainRevoked);
    assert_eq!(refused.domain, "sub.owned.example");
}

#[test]
fn domain_matching_and_state_file_domain_extraction_handle_subdomains_and_storage_state() {
    assert!(domain_matches("owned.example", "owned.example"));
    assert!(domain_matches("a.b.owned.example", "owned.example"));
    assert!(!domain_matches("notowned.example", "owned.example"));
    assert_eq!(
        normalize_domain(".App.Example."),
        Some("app.example".to_owned())
    );
    assert_eq!(normalize_domain("*"), None);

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
