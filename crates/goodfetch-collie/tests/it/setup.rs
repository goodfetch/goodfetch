//! Exposed Daemon one-time setup through Collie's executable (ADR 0049;
//! ticket #668): a fresh Exposed Daemon refuses requests with `setup_required`
//! until its setup code (from `daemon.setup_token` or printed once to stdout
//! logs) is submitted via `daemon.setup`, never prints the code a second time
//! or anywhere in the Audit log, and stays set up across restarts.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests write certificate files and inspect the Daemon's Audit log"
)]

use goodfetch_engine::home::Home;
use goodfetch_test_support::{Canaries, Canary, DaemonEndpoint, Output, SecretKind, TestEnv};
use serde_json::json;

use crate::daemon_run::{ANY_PORT, Foreground, token};
use crate::endpoint::audit_entries;
use crate::tls::{Certificate, call_over_lines, complete_setup_over_lines, serving_tls};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// Without `daemon.setup_token`, a fresh Exposed Daemon prints one setup code
/// once to its startup log, refuses requests with `setup_required` until
/// `daemon.setup` completes, never leaks the setup code in any later log line
/// or Audit log entry (Secret canary), records `exposed_daemon_set_up`, and
/// remains set up on restart without printing a new code.
///
/// Covers: story:4-27, error:setup_required, operation:daemon.setup
#[test]
fn fresh_exposed_daemon_prints_setup_code_once_and_persists_setup_across_restarts() {
    let env = TestEnv::new();
    let cert = Certificate::generated();
    let (mut daemon, address, _files) = serving_tls(&env, &cert);
    let daemon_token = token(&env);

    let setup_code = daemon
        .setup_code()
        .expect("fresh Exposed Daemon prints one-time setup code once");
    let setup_line_index = daemon
        .logged
        .iter()
        .position(|line| line.contains(&setup_code))
        .expect("setup code logged at startup");

    let before = call_over_lines(
        address,
        &cert.trusted,
        &daemon_token,
        "daemon.status",
        &json!({}),
    );
    assert_eq!(before["error"]["data"]["code"], json!("setup_required"));
    assert_eq!(before["error"]["data"]["reason"], json!("pending"));

    let setup_reply = complete_setup_over_lines(address, &cert.trusted, &daemon_token, &setup_code);
    assert!(
        setup_reply["result"]["completed_at"].is_string(),
        "{setup_reply}"
    );

    let second = complete_setup_over_lines(address, &cert.trusted, &daemon_token, &setup_code);
    assert_eq!(second["error"]["data"]["code"], json!("setup_required"));
    assert_eq!(
        second["error"]["data"]["reason"],
        json!("already_completed")
    );

    let after = call_over_lines(
        address,
        &cert.trusted,
        &daemon_token,
        "daemon.status",
        &json!({}),
    );
    assert_eq!(after["result"]["product"], json!("collie"));
    assert!(daemon.terminate());

    // Secret canary search on EVERY log line after the first announcement and
    // on the Audit log.
    let mut canaries = Canaries::new(env.seed());
    canaries.add(Canary::known(
        "generated-setup-code",
        SecretKind::EndpointToken,
        &setup_code,
    ));
    let later_logs = daemon.logged[setup_line_index + 1..].join("\n");
    let home = Home::new(env.home().to_path_buf());
    let (audit_log, audit_head) = (home.audit_log(), home.audit_log_head());
    let leaks = canaries
        .leaks(&[
            Output::Bytes {
                name: "Daemon logs after first setup announcement",
                bytes: later_logs.as_bytes(),
            },
            Output::Path(&audit_log),
            Output::Path(&audit_head),
        ])
        .unwrap();
    assert_eq!(leaks, vec![]);

    let entries = audit_entries(&env);
    assert!(
        entries
            .iter()
            .any(|entry| entry["kind"] == json!("exposed_daemon_set_up")),
        "{entries:#?}"
    );

    // Restarting on the same home stays set up and prints no setup code.
    let mut restarted = Foreground::start(&env, COLLIE, &[]);
    let DaemonEndpoint::Tcp(restarted_addr) = restarted.serving() else {
        panic!("`daemon run` listens on TCP");
    };
    assert_eq!(restarted.setup_code(), None);
    let restarted_status = call_over_lines(
        restarted_addr,
        &cert.trusted,
        &daemon_token,
        "daemon.status",
        &json!({}),
    );
    assert_eq!(restarted_status["result"]["product"], json!("collie"));
    assert!(restarted.terminate());
}

/// With `daemon.setup_token` set to an `env:` Secret reference, the Exposed
/// Daemon uses that code, never logs it at all (Secret canary over ALL logs
/// and the Audit log), and completes setup with it.
///
/// Covers: story:4-27, setting:daemon.setup_token, error:setup_required, operation:daemon.setup
#[test]
fn exposed_daemon_uses_daemon_setup_token_reference_without_logging_it() {
    let env = TestEnv::new();
    let cert = Certificate::generated();
    let cert_file = env.folder().join("daemon.crt");
    let key_file = env.folder().join("daemon.key");
    let key_pair = rcgen::KeyPair::generate().unwrap();
    let generated = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .unwrap()
        .self_signed(&key_pair)
        .unwrap();
    std::fs::write(&cert_file, generated.pem()).unwrap();
    std::fs::write(&key_file, key_pair.serialize_pem()).unwrap();
    let _ = cert;

    let mut canaries = Canaries::new(env.seed());
    let setup_canary = canaries.plant(SecretKind::EndpointToken);
    let setup_value = setup_canary.value().to_owned();

    env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\n\
         daemon.tls.cert_file = \"{}\"\n\
         daemon.tls.key_file = \"{}\"\n\
         daemon.setup_token = \"env:GOODFETCH_TEST_SETUP_TOKEN\"\n",
        cert_file.display(),
        key_file.display(),
    ));

    let mut daemon = Foreground::start(
        &env,
        COLLIE,
        &[("GOODFETCH_TEST_SETUP_TOKEN", &setup_value)],
    );
    let DaemonEndpoint::Tcp(address) = daemon.serving() else {
        panic!("`daemon run` listens on TCP");
    };
    assert_eq!(daemon.setup_code(), None);
    let daemon_token = token(&env);

    let before = call_over_lines(
        address,
        generated.der(),
        &daemon_token,
        "daemon.status",
        &json!({}),
    );
    assert_eq!(before["error"]["data"]["code"], json!("setup_required"));

    let completed =
        complete_setup_over_lines(address, generated.der(), &daemon_token, &setup_value);
    assert!(
        completed["result"]["completed_at"].is_string(),
        "{completed}"
    );

    let after = call_over_lines(
        address,
        generated.der(),
        &daemon_token,
        "daemon.status",
        &json!({}),
    );
    assert_eq!(after["result"]["product"], json!("collie"));
    assert!(daemon.terminate());

    let all_logs = daemon.logged.join("\n");
    let home = Home::new(env.home().to_path_buf());
    let (audit_log, audit_head) = (home.audit_log(), home.audit_log_head());
    let leaks = canaries
        .leaks(&[
            Output::Bytes {
                name: "all Daemon logs",
                bytes: all_logs.as_bytes(),
            },
            Output::Path(&audit_log),
            Output::Path(&audit_head),
        ])
        .unwrap();
    assert_eq!(leaks, vec![]);
}
