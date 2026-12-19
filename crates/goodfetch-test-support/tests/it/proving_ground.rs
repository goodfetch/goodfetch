//! `ProvingGround::start`: the commit's Proving ground started from a seed on
//! port 0 under the test's environment, with the `resolve` mapping of its
//! host names, its certificate authority and its network fixtures, so a
//! test reaches its pages, its forward proxies and its connection record
//! with no setup of its own (ADRs 0059 and 0063).

use std::time::Duration;

use goodfetch_test_support::{ProvingGround, ProvingGroundError, ReportedAddressError, TestEnv};
use serde_json::Value;

use crate::{get, make_executable, requested_from, still_answers};

/// The Proving ground's own task list, which names the seed it serves.
fn tasks(proving_ground: &ProvingGround) -> Value {
    let address = proving_ground.address().to_string();
    let answer = get(&address, &address, "/tasks");
    assert_eq!(answer.status, 200, "{}", answer.body);
    answer.json()
}

#[test]
fn a_started_proving_ground_answers_on_its_address_with_the_seed_asked_for() {
    let env = TestEnv::new();

    let proving_ground = ProvingGround::start(&env, 341).unwrap();

    assert_eq!(proving_ground.description().seed, 341);
    assert_eq!(tasks(&proving_ground)["proving_ground"]["seed"], 341);
}

#[test]
fn two_proving_grounds_answer_on_different_ports_each_with_its_own_seed() {
    let env = TestEnv::new();

    let first = ProvingGround::start(&env, 1).unwrap();
    let second = ProvingGround::start(&env, 2).unwrap();

    assert_ne!(first.address().port(), second.address().port());
    assert_eq!(tasks(&first)["proving_ground"]["seed"], 1);
    assert_eq!(tasks(&second)["proving_ground"]["seed"], 2);
}

/// Gone: nothing at its address answers as it, though another program may
/// have bound the port it freed (#2038).
#[test]
fn a_dropped_proving_ground_is_gone() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 341).unwrap();
    let address = proving_ground.address().to_string();
    let source = requested_from(&address);
    let before = still_answers(&address, source);

    drop(proving_ground);

    assert_eq!((before, still_answers(&address, source)), (true, false));
}

/// Stopped, it is interrupted as Ctrl-C does, so it ends its connections
/// and undoes any network shaping before it exits, where a kill would
/// leave the shaping in place.
#[cfg(unix)]
#[test]
fn a_stopped_proving_ground_exits_of_its_own_once_interrupted() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 341).unwrap();

    let status = proving_ground.stop().unwrap();

    assert!(status.success(), "{status}");
}

#[test]
fn a_program_that_never_prints_its_line_fails_at_the_deadline() {
    let env = TestEnv::new();
    let program = silent_program(&env);

    let started = ProvingGround::start_program(&env, &program, 341, Duration::from_millis(200));

    assert!(
        matches!(
            started,
            Err(ProvingGroundError::Line(ReportedAddressError::Deadline(_)))
        ),
        "{:?}",
        started.err()
    );
}

/// A program that prints nothing and waits for its standard input, in the
/// test's folder: a shell script on Unix, a batch file on Windows.
fn silent_program(env: &TestEnv) -> std::path::PathBuf {
    if cfg!(windows) {
        let path = env.folder().join("silent.cmd");
        std::fs::write(&path, "@set /p line=\r\n").unwrap();
        path
    } else {
        let path = env.folder().join("silent");
        std::fs::write(&path, "#!/bin/sh\nread line\n").unwrap();
        make_executable(&path);
        path
    }
}

#[test]
fn the_resolve_mapping_reaches_catalog_test() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 341).unwrap();
    let description = proving_ground.description();
    let host = format!("catalog.test:{}", proving_ground.address().port());

    let answer = get(
        &format!(
            "{}:{}",
            description.resolve["catalog.test"],
            proving_ground.address().port()
        ),
        &host,
        "/catalog/1",
    );

    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(answer.body.contains("/products/P-0001"), "{}", answer.body);
}

/// Windows' `CreateProcessW` takes a command line of at most 32,767
/// characters. Half of it is left to the browser's path, its profile folder
/// and its other flags, so the mapping's own argument gets the other half.
const HOST_RESOLVER_RULES_BUDGET: usize = 32_767 / 2;

/// The browser argument the engine gives Chromium for `resolve`: one
/// `MAP host addr` rule per host, joined by `, ` (the form
/// `goodfetch-page`'s launch arguments write, which test support cannot
/// reach).
fn host_resolver_rules(resolve: &std::collections::BTreeMap<String, String>) -> String {
    let rules: Vec<String> = resolve
        .iter()
        .map(|(host, address)| format!("MAP {host} {address}"))
        .collect();
    format!("--host-resolver-rules={}", rules.join(", "))
}

/// The default mapping, which every engine and browser a test starts takes,
/// fits a Windows command line: the 1,000 politeness hosts alone would
/// overflow it (#412).
#[test]
fn the_default_mapping_fits_a_windows_browser_command_line() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 341).unwrap();

    let length = host_resolver_rules(&proving_ground.description().resolve).len();

    assert!(
        length <= HOST_RESOLVER_RULES_BUDGET,
        "{length} > {HOST_RESOLVER_RULES_BUDGET}"
    );
}

/// The multi-domain site's hosts are left out of the default mapping, and
/// a test that crawls it asks for them by name, each mapped to the
/// Proving ground's address.
#[test]
fn the_politeness_hosts_are_mapped_only_when_asked_for() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 341).unwrap();
    let ip = proving_ground.address().ip().to_string();

    let default = proving_ground.description().resolve;
    let politeness = proving_ground.politeness_resolve();

    assert!(
        !default.keys().any(|host| host.starts_with("polite-")),
        "{default:?}"
    );
    assert!(default.contains_key("catalog.test"), "{default:?}");
    assert_eq!(politeness.len(), 1000);
    assert_eq!(politeness.get("polite-1.localhost"), Some(&ip));
    assert_eq!(politeness.get("polite-1000.localhost"), Some(&ip));
}

#[test]
fn the_open_forward_proxy_reaches_catalog_test_and_the_connection_record_holds_its_relay() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 341).unwrap();
    let fixtures = proving_ground.description().fixtures;
    let url = proving_ground.url("catalog.test", "/catalog/1");
    let host = url.trim_start_matches("http://").split('/').next().unwrap();

    let answer = get(&fixtures.proxies["open"], host, &url);

    assert_eq!(answer.status, 200, "{}", answer.body);
    let record = connection_record(&fixtures.connections);
    assert_eq!(record["relays"][0]["proxy"], "open");
    assert_eq!(record["relays"][0]["target"], url.as_str());
    assert_eq!(record["relays"][0]["outcome"], "relayed");
}

/// The connection record at its URL, `http://<address>/observations`.
fn connection_record(url: &str) -> Value {
    let rest = url.strip_prefix("http://").unwrap();
    let (address, path) = rest.split_at(rest.find('/').unwrap());
    let answer = get(address, address, path);
    assert_eq!(answer.status, 200, "{}", answer.body);
    answer.json()
}

#[test]
fn the_certificate_authority_file_holds_the_one_the_proving_ground_serves_under() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 341).unwrap();
    let address = proving_ground.address().to_string();

    let file = std::fs::read_to_string(&proving_ground.description().ca).unwrap();

    let served = get(&address, &address, "/certificate-authority");
    assert!(file.starts_with("-----BEGIN CERTIFICATE-----"), "{file}");
    assert_eq!(file, served.body);
}
