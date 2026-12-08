//! The Cloud-readiness conformance suite's gateway target kind (spec #586,
//! ADRs 0068 and 0096) against the Stub gateway, reached by its address as
//! Goodfetch Cloud's gateway is from its own repository, over `http` and
//! over `https` through a TLS terminator in front of it: every gateway case
//! passes, and the document it writes is a valid `conformance` result
//! document, kept where `just test` gathers them so the Feature report
//! reads its cases (ADR 0072). A gateway that runs no Foxhound engine
//! refuses a Foxhound Client at `hello` with `not_in_product`.
#![expect(
    clippy::disallowed_methods,
    reason = "a synchronous test reads TESTING.md, keeps its result document and builds the runtime its TLS terminator runs on"
)]

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use goodfetch_conformance::{
    GatewayAddress, GatewaySuite, GatewayTarget, ProvingGround, run_gateway_suite,
};
use goodfetch_protocol::catalog::PROTOCOL_VERSION;
use goodfetch_protocol::result_document::{
    CapabilityResult, CaseOutcome, LoadedDocument, Outcome, ResultDocument, read,
};
use goodfetch_test_support::{
    ProvingGround as LocalProvingGround, RESULT_DOCUMENTS_VARIABLE, TestEnv, Variables, tools,
};
use rstest::rstest;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use secrecy::SecretString;
use serde_json::{Value, json};
use tungstenite::Message;

use crate::gateway::{Gateway, TOKEN};

/// This commit's Product version.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How the suite reaches the Stub gateway.
#[derive(Clone, Copy)]
enum Reached {
    /// At its own `http` address.
    Plain,
    /// At `https://localhost`, through a TLS terminator in front of it.
    BehindTls,
}

/// The Stub gateway as the gateway target, reached as `reached` says; the
/// TLS terminator runs on `runtime`.
fn target(gateway: &Gateway, reached: Reached, runtime: &tokio::runtime::Runtime) -> GatewayTarget {
    let (address, trusted_certificates) = match reached {
        Reached::Plain => (gateway.address.clone(), Vec::new()),
        Reached::BehindTls => {
            let upstream = gateway.address.trim_start_matches("http://").to_owned();
            let (port, authority) = terminate_tls(runtime, upstream);
            (format!("https://localhost:{port}/"), vec![authority])
        }
    };
    GatewayTarget {
        name: "goodfetch-stub-gateway".to_owned(),
        address: GatewayAddress::parse(&address).unwrap(),
        token: SecretString::from(TOKEN),
        trusted_certificates,
    }
}

/// A TLS terminator on loopback, as an upstream terminator stands in front
/// of a gateway: it takes TLS for `localhost` under a certificate its own
/// authority signs and relays the bytes to `upstream`. Its port and its
/// authority's certificate (DER).
#[expect(
    clippy::disallowed_methods,
    reason = "the stand-in terminator, outside the gateway, runs its accept loop and connections on the test's runtime (ADR 0062)"
)]
#[expect(
    clippy::disallowed_types,
    reason = "the stand-in terminator opens its own sockets, outside the gateway (ADR 0060)"
)]
fn terminate_tls(runtime: &tokio::runtime::Runtime, upstream: String) -> (u16, Vec<u8>) {
    let authority_key = rcgen::KeyPair::generate().unwrap();
    let mut authority_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    authority_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let authority = authority_params.self_signed(&authority_key).unwrap();
    let issuer = rcgen::Issuer::new(authority_params, authority_key);
    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let leaf = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .unwrap()
        .signed_by(&leaf_key, &issuer)
        .unwrap();
    #[expect(
        deprecated,
        reason = "rustls 0.23.48 deprecated ring::default_provider for lacking post-quantum algorithms; workspace uses ring rather than aws-lc-rs"
    )]
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![leaf.der().clone()],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
    )
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind(SocketAddr::new(
            Ipv4Addr::LOCALHOST.into(),
            0,
        )))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    runtime.spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (acceptor, upstream) = (acceptor.clone(), upstream.clone());
            tokio::spawn(async move {
                let (Ok(mut client), Ok(mut gateway)) = (
                    acceptor.accept(tcp).await,
                    tokio::net::TcpStream::connect(upstream.as_str()).await,
                ) else {
                    return;
                };
                let _ = tokio::io::copy_bidirectional(&mut client, &mut gateway).await;
            });
        }
    });
    (port, authority.der().to_vec())
}

/// Keeps `document` as `conformance-cloud-readiness-gateway.json` where
/// `just test` gathers the result documents, when it runs the test.
fn keep(document: &ResultDocument) {
    let Some(folder) = Variables::from_process()
        .get(RESULT_DOCUMENTS_VARIABLE)
        .map(PathBuf::from)
    else {
        return;
    };
    std::fs::create_dir_all(&folder).unwrap();
    let mut bytes = serde_json::to_vec_pretty(document).unwrap();
    bytes.push(b'\n');
    std::fs::write(
        folder.join("conformance-cloud-readiness-gateway.json"),
        bytes,
    )
    .unwrap();
}

/// Covers: story:14-73, story:14-21
#[rstest]
#[case::at_its_own_address(Reached::Plain)]
#[case::behind_a_tls_terminator(Reached::BehindTls)]
fn every_gateway_case_passes_on_the_stub_gateway_reached_by_its_address(#[case] reached: Reached) {
    let env = TestEnv::new();
    let local = LocalProvingGround::start(&env, env.seed()).unwrap();
    let proving_ground = ProvingGround::local(&local.address().to_string());
    let gateway = Gateway::start(&env);
    let runtime = goodfetch_runtime::multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();

    let document = run_gateway_suite(
        &GatewaySuite::embedded(),
        &target(&gateway, reached, &runtime),
        &proving_ground,
    )
    .unwrap();

    let failed: Vec<(String, Vec<String>)> = document
        .capabilities()
        .iter()
        .flat_map(CapabilityResult::cases)
        .filter(|case| case.outcome() != CaseOutcome::Passed)
        .map(|case| {
            let checks = case
                .facts()
                .entries
                .iter()
                .flat_map(|entry| &entry.checks)
                .filter(|check| !check.passed)
                .map(|check| check.name.clone())
                .collect();
            (case.facts().id.clone(), checks)
        })
        .collect();
    assert_eq!(failed, Vec::<(String, Vec<String>)>::new());
    let written = ResultDocument::Conformance(document);
    if matches!(reached, Reached::Plain) {
        keep(&written);
    }
    let reread = read(&serde_json::to_vec(&written).unwrap()).unwrap();
    let LoadedDocument::Conformance(reread) = reread else {
        panic!("the gateway suite wrote no `conformance` document");
    };
    assert!(
        reread
            .capabilities()
            .iter()
            .all(|capability| capability.outcome() == Outcome::Proved)
    );
}

/// Covers: story:14-13, story:14-75
#[test]
fn testing_md_lists_every_cloud_readiness_case_with_its_covers() {
    // TESTING.md's "Levels and layout" section, in its own file.
    let testing = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/testing/levels-and-layout.md"),
    )
    .unwrap();
    // Found by its heading line, the part `xtask affected` reads it as.
    let mut section = testing.lines();
    assert!(
        section.any(|line| line.trim_end() == "### The Cloud-readiness conformance suite"),
        "TESTING.md's Levels and layout has the subsection"
    );
    let lines: Vec<&str> = section
        .take_while(|line| !line.starts_with("## ") && !line.starts_with("### "))
        .filter(|line| line.starts_with("- `"))
        .collect();

    let missing: Vec<String> = GatewaySuite::embedded()
        .case_list()
        .capabilities
        .iter()
        .flat_map(|capability| &capability.cases)
        .filter(|case| {
            !lines.iter().any(|line| {
                line.starts_with(&format!("- `{}`", case.id))
                    && case
                        .covers
                        .iter()
                        .all(|feature| line.contains(&format!("`{}`", feature.as_str())))
            })
        })
        .map(|case| case.id.clone())
        .collect();

    assert_eq!(missing, Vec::<String>::new());
    assert_eq!(
        lines.len(),
        GatewaySuite::embedded()
            .case_list()
            .capabilities
            .iter()
            .map(|capability| capability.cases.len())
            .sum::<usize>(),
        "the subsection lists a case the case list does not declare"
    );
}

/// Covers: story:14-15
#[test]
fn a_gateway_that_runs_no_foxhound_engine_refuses_a_foxhound_client_at_hello() {
    let env = TestEnv::new();
    let gateway = Gateway::start_without_foxhound(&env);
    let mut socket = gateway.socket();
    socket
        .send(Message::text(
            json!({"jsonrpc": "2.0", "id": 1, "method": "hello", "params": {
                "protocol_version": PROTOCOL_VERSION.to_string(),
                "surface": "rust",
                "token": TOKEN,
                "needs": "foxhound",
                "product_version": VERSION,
            }})
            .to_string(),
        ))
        .unwrap();

    let Message::Text(answer) = socket.read().unwrap() else {
        panic!("the gateway answered no text");
    };
    let answer: Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(
        (
            &answer["error"]["data"]["code"],
            &answer["error"]["data"]["needs"]
        ),
        (&json!("not_in_product"), &json!("foxhound")),
        "{answer}"
    );
}

/// Covers: story:14-18, story:14-19
#[test]
fn a_gateway_that_runs_no_foxhound_engine_refuses_a_foxhound_recipe_start_with_not_in_product() {
    let env = TestEnv::new();
    let gateway = Gateway::start_without_foxhound(&env);
    let mut socket = gateway.socket();
    socket
        .send(Message::text(
            json!({"jsonrpc": "2.0", "id": 1, "method": "hello", "params": {
                "protocol_version": PROTOCOL_VERSION.to_string(),
                "surface": "rust",
                "token": TOKEN,
                "needs": "collie",
                "product_version": VERSION,
            }})
            .to_string(),
        ))
        .unwrap();
    let Message::Text(hello_reply) = socket.read().unwrap() else {
        panic!("the gateway answered no text");
    };
    let hello_reply: Value = serde_json::from_str(&hello_reply).unwrap();
    assert_eq!(
        hello_reply["result"]["product"],
        json!("collie"),
        "{hello_reply}"
    );

    socket
        .send(Message::text(
            json!({"jsonrpc": "2.0", "id": 2, "method": "run.start", "params": {
                "run_id": "foxhound-recipe-on-collie-gateway",
                "recipe": {
                    "version": "0.1",
                    "name": "catalog-crawl",
                    "product": "foxhound",
                    "entry": { "program": "index.js" },
                    "runtime": { "language": "node", "version": "24" },
                },
            }})
            .to_string(),
        ))
        .unwrap();
    let Message::Text(refused) = socket.read().unwrap() else {
        panic!("the gateway answered no text");
    };
    let refused: Value = serde_json::from_str(&refused).unwrap();
    let data = &refused["error"]["data"];
    assert_eq!(
        (
            &data["code"],
            &data["product"],
            &data["needs"],
            &data["requested"],
            data.get("install").is_none(),
            data.get("recipe").is_none(),
        ),
        (
            &json!("not_in_product"),
            &json!("collie"),
            &json!("foxhound"),
            &json!("catalog-crawl"),
            true,
            true,
        ),
        "{refused}"
    );

    // The failed Foxhound Recipe start released its reserved Run ID slot,
    // so a Collie start with the same Run ID succeeds cleanly.
    socket
        .send(Message::text(
            json!({"jsonrpc": "2.0", "id": 3, "method": "run.start", "params": {
                "run_id": "foxhound-recipe-on-collie-gateway",
            }})
            .to_string(),
        ))
        .unwrap();
    let Message::Text(started) = socket.read().unwrap() else {
        panic!("the gateway answered no text");
    };
    let started: Value = serde_json::from_str(&started).unwrap();
    assert_eq!(
        started["result"]["run_id"],
        json!("foxhound-recipe-on-collie-gateway"),
        "{started}"
    );
}

fn read_audit_entries(path: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("audit entry is valid JSON"))
        .collect()
}

fn assert_cookie_replay_refused(reply: &Value, expected_reason: &str, expected_domain: &str) {
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("setting_locked"),
        "expected typed policy refusal `setting_locked`, got: {reply}"
    );
    assert_eq!(
        reply["error"]["data"]["limit"]["key"],
        json!("cloud.cookie_replay_policy"),
        "{reply}"
    );
    assert_eq!(
        reply["error"]["data"]["limit"]["value"]["reason"],
        json!(expected_reason),
        "{reply}"
    );
    assert_eq!(
        reply["error"]["data"]["limit"]["value"]["domain"],
        json!(expected_domain),
        "{reply}"
    );
}

fn write_storage_state(path: &Path, domains: &[&str]) {
    let cookies: Vec<Value> = domains
        .iter()
        .enumerate()
        .map(|(index, domain)| {
            json!({
                "name": format!("sid{index}"),
                "value": "secret",
                "domain": format!(".{domain}"),
                "path": "/",
                "httpOnly": true,
                "secure": true,
                "sameSite": "Lax",
            })
        })
        .collect();
    std::fs::write(
        path,
        json!({ "cookies": cookies, "origins": [] }).to_string(),
    )
    .unwrap();
}

fn start_with_source(source: &Value) -> Value {
    json!({ "settings": { "session": { "source": source } } })
}

/// Ticket #4599 AC 1 & AC 6: A Cloud virtual-browser Run attempting to import,
/// store, or replay `storageState`, cookies, a Cloud Saved identity, or a
/// session export bundle against an unverified third-party domain is refused
/// before Session start with a typed policy error and an Audit log entry.
#[test]
fn cloud_virtual_browser_refuses_unverified_cookie_replay_before_session_start_with_audit_log() {
    let env = TestEnv::new();
    let audit_log = env.folder().join("cloud-audit.jsonl");
    let storage_state = env.folder().join("thirdparty-state.json");
    write_storage_state(&storage_state, &["thirdparty.example"]);
    let policy = json!({
        "verified_domains": ["verified.example"],
        "authorized_domains": ["authorized.example"],
        "saved_identity_domains": { "thirdparty-login": ["thirdparty.example"] },
    });
    let gateway = Gateway::start_with_policy(&env, Some(&policy), &audit_log);
    let mut client = gateway.connection("collie");

    let unverified_starts = [
        (
            json!({ "kind": "cookie_header", "header": "sid=abc", "domain": "thirdparty.example" }),
            "thirdparty.example",
        ),
        (
            json!({ "kind": "state_file", "path": storage_state.to_string_lossy(), "format": "storage_state" }),
            "thirdparty.example",
        ),
        (
            json!({
                "kind": "state_file",
                "path": env.folder().join("bundle.age").to_string_lossy(),
                "format": "session_export",
                "key": "env:EXPORT_KEY",
            }),
            "<undeclared>",
        ),
        (
            json!({ "kind": "saved_identity", "name": "thirdparty-login" }),
            "thirdparty.example",
        ),
    ];
    for (source, expected_domain) in unverified_starts {
        let reply = client.call("run.start", &start_with_source(&source));
        assert_cookie_replay_refused(&reply, "domain_unverified", expected_domain);
    }

    let import_refused = client.call(
        "identity.import",
        &json!({
            "name": "thirdparty-import",
            "source": { "kind": "cookie_header", "header": "sid=abc", "domain": "thirdparty.example" },
        }),
    );
    assert_cookie_replay_refused(&import_refused, "domain_unverified", "thirdparty.example");

    let listed = client.call("run.list", &json!({}));
    assert_eq!(listed["result"]["runs"], json!([]), "{listed}");

    let run_id = client.start("run.start", &json!({}));
    let session_refused = client.call(
        "run.new_session",
        &json!({
            "run_id": run_id,
            "source": { "kind": "cookie_header", "header": "sid=abc", "domain": "thirdparty.example" },
        }),
    );
    assert_cookie_replay_refused(&session_refused, "domain_unverified", "thirdparty.example");

    let entries = read_audit_entries(&audit_log);
    assert_eq!(entries.len(), 6, "expected 6 audit entries: {entries:?}");
    assert!(
        entries.iter().all(
            |entry| entry["event"] == json!("cloud_cookie_replay_refused")
                && entry["reason"] == json!("domain_unverified")
        ),
        "{entries:?}"
    );
}

/// Ticket #4599 AC 2 & AC 6: A Cloud virtual-browser Run targeting a domain
/// with verified Tenant ownership or recorded written target-operator
/// authorization is admitted under the Tenant's Cloud Operator policy.
#[test]
fn cloud_virtual_browser_admits_verified_and_authorized_domains() {
    let env = TestEnv::new();
    let audit_log = env.folder().join("cloud-audit.jsonl");
    let authorized_state = env.folder().join("authorized-state.json");
    write_storage_state(&authorized_state, &["authorized.example"]);
    let smuggled_state = env.folder().join("smuggled-state.json");
    write_storage_state(&smuggled_state, &["verified.example", "thirdparty.example"]);

    let policy = json!({
        "verified_domains": ["verified.example"],
        "authorized_domains": ["authorized.example"],
        "saved_identity_domains": { "owned-identity": ["verified.example"] },
    });
    let gateway = Gateway::start_with_policy(&env, Some(&policy), &audit_log);
    let mut client = gateway.connection("collie");

    let verified_run = client.start(
        "run.start",
        &start_with_source(&json!({
            "kind": "cookie_header",
            "header": "sid=owned",
            "domain": "app.verified.example",
        })),
    );
    assert_ne!(verified_run, "");

    let authorized_run = client.start(
        "run.start",
        &start_with_source(&json!({
            "kind": "state_file",
            "path": authorized_state.to_string_lossy(),
            "format": "storage_state",
            "domains": ["authorized.example"],
        })),
    );
    assert_ne!(authorized_run, "");

    let saved_run = client.start(
        "run.start",
        &start_with_source(&json!({ "kind": "saved_identity", "name": "owned-identity" })),
    );
    assert_ne!(saved_run, "");

    let smuggled = client.call(
        "run.start",
        &start_with_source(&json!({
            "kind": "state_file",
            "path": smuggled_state.to_string_lossy(),
            "format": "storage_state",
            "domains": ["verified.example"],
        })),
    );
    assert_cookie_replay_refused(&smuggled, "domain_unverified", "thirdparty.example");
}

/// Ticket #4599 AC 3 & AC 6: A Cloud Run executing through the customer's own
/// local Browser host (`browser.host.mode = "personal"`) is admitted without
/// domain-ownership verification and without uploading cookies into Cloud
/// virtual-browser state.
#[test]
fn cloud_run_through_personal_browser_host_is_admitted_without_uploading_cookies() {
    let env = TestEnv::new();
    let audit_log = env.folder().join("cloud-audit.jsonl");
    // Default-deny policy: zero verified or authorized domains.
    let gateway = Gateway::start_with_policy(&env, None, &audit_log);
    let mut client = gateway.connection("collie");

    let personal_run = client.start(
        "run.start",
        &json!({
            "settings": {
                "browser": {
                    "host": {
                        "address": "127.0.0.1:9444",
                        "token": "env:BROWSER_HOST_TOKEN",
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
    );
    assert_ne!(personal_run, "");

    // Contrast: an operator-hosted Cloud Browser host (`mode = "hosted"`) is
    // still a Cloud virtual browser and is refused on unverified domains.
    let hosted_refused = client.call(
        "run.start",
        &json!({
            "settings": {
                "browser": {
                    "host": {
                        "address": "127.0.0.1:9444",
                        "token": "env:BROWSER_HOST_TOKEN",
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
    );
    assert_cookie_replay_refused(&hosted_refused, "domain_unverified", "thirdparty.example");
}

/// Ticket #4599 AC 4 & AC 6: Adding a domain to Goodfetch Cloud's
/// revoked-domain kill switch immediately refuses new Cloud virtual-browser
/// authenticated Runs for that domain, terminates active Cloud authenticated
/// Sessions/Runs targeting it, and records both the revocation and each refusal
/// in the Cloud Audit log.
#[test]
fn revoked_domain_kill_switch_refuses_new_runs_terminates_active_sessions_and_audits() {
    let env = TestEnv::new();
    let audit_log = env.folder().join("cloud-audit.jsonl");
    let policy = json!({
        "verified_domains": ["verified.example"],
    });
    let gateway = Gateway::start_with_policy(&env, Some(&policy), &audit_log);
    let mut client = gateway.connection("collie");

    let active_run = client.start(
        "run.start",
        &json!({
            "settings": {
                "session": {
                    "source": {
                        "kind": "cookie_header",
                        "header": "sid=active",
                        "domain": "verified.example",
                    }
                }
            }
        }),
    );

    // Unauthenticated revocation attempt is rejected with 401.
    let unauth_status = ureq::post(format!("{}/admin/revoked-domains", gateway.address))
        .config()
        .http_status_as_error(false)
        .build()
        .send_json(json!({ "domain": "verified.example" }))
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(unauth_status, 401);

    // Authorized operator triggers the kill switch.
    let mut response = ureq::post(format!("{}/admin/revoked-domains", gateway.address))
        .header("Authorization", &format!("Bearer {TOKEN}"))
        .send_json(json!({
            "domain": "verified.example",
            "reason": "target operator revocation",
        }))
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let revoked_body: Value =
        serde_json::from_str(&response.body_mut().read_to_string().unwrap()).unwrap();
    assert_eq!(revoked_body["domain"], json!("verified.example"));
    assert_eq!(revoked_body["revoked"], json!(true));
    assert_eq!(revoked_body["terminated_runs"], json!([active_run]));

    // New Cloud virtual-browser authenticated Runs targeting the revoked domain
    // (or any subdomain) are immediately refused.
    let new_root = client.call(
        "run.start",
        &json!({
            "settings": {
                "session": {
                    "source": {
                        "kind": "cookie_header",
                        "header": "sid=new",
                        "domain": "verified.example",
                    }
                }
            }
        }),
    );
    assert_cookie_replay_refused(&new_root, "domain_revoked", "verified.example");

    let new_sub = client.call(
        "run.start",
        &json!({
            "settings": {
                "session": {
                    "source": {
                        "kind": "cookie_header",
                        "header": "sid=new-sub",
                        "domain": "shop.verified.example",
                    }
                }
            }
        }),
    );
    assert_cookie_replay_refused(&new_sub, "domain_revoked", "shop.verified.example");

    // Active run was stopped immediately on the engine: opening a Session on it
    // fails with `run_ended` (not admitted).
    let after_revoke = client.call("run.new_session", &json!({ "run_id": active_run }));
    assert!(
        after_revoke.get("error").is_some(),
        "expected terminated run to refuse new sessions, got: {after_revoke}"
    );

    // Cloud Audit log records both the revocation and each refusal.
    let entries = read_audit_entries(&audit_log);
    assert!(
        entries.iter().any(|entry| {
            entry["event"] == json!("cloud_domain_revoked")
                && entry["domain"] == json!("verified.example")
                && entry["reason"] == json!("target operator revocation")
        }),
        "missing revocation audit entry: {entries:?}"
    );
    let revocation_refusals = entries
        .iter()
        .filter(|entry| {
            entry["event"] == json!("cloud_cookie_replay_refused")
                && entry["reason"] == json!("domain_revoked")
        })
        .count();
    assert_eq!(revocation_refusals, 2, "{entries:?}");
}

/// Ticket #4599 AC 5: Open-source Collie and Foxhound executables carry no
/// Cloud-only restrictions on local Saved identities, `session.source` imports,
/// or user-owned session export bundles (ADRs 0001, 0018, and 0096).
#[test]
fn open_source_collie_engine_has_no_cloud_cookie_replay_restrictions() {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::process::Stdio;

    let env = TestEnv::new();
    let collie = tools().unwrap().collie.unwrap();
    let mut command = env.process_command(&collie);
    command
        .arg("attached-engine")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let child = env.spawn(&mut command).unwrap();
    let mut stdin = child.child().stdin.take().unwrap();
    let mut stdout = BufReader::new(child.child().stdout.take().unwrap());

    let mut rpc = |id: u64, method: &str, params: Value| -> Value {
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        loop {
            line.clear();
            stdout.read_line(&mut line).unwrap();
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg["id"] == json!(id) {
                return msg;
            }
        }
    };

    let hello = rpc(
        1,
        "hello",
        json!({
            "protocol_version": PROTOCOL_VERSION.to_string(),
            "surface": "rust",
            "needs": "collie",
            "product_version": VERSION,
        }),
    );
    assert_eq!(hello["result"]["product"], json!("collie"), "{hello}");

    let started = rpc(
        2,
        "run.start",
        json!({
            "settings": {
                "session": {
                    "source": {
                        "kind": "cookie_header",
                        "header": "sid=local",
                        "domain": "thirdparty.example",
                    }
                }
            }
        }),
    );
    assert!(
        started["result"]["run_id"].as_str().is_some(),
        "open-source Collie must allow local session.source without Cloud domain verification: {started}"
    );
    drop(stdin);
    let _ = child.interrupt_and_wait(std::time::Duration::from_secs(5));
}
