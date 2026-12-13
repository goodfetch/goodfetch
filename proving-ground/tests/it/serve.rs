//! `serve`'s first output line: one JSON object with the bound address, the
//! version, the seed, the network profile with its calibration (the
//! `network` tests), and the address of each network fixture with the
//! proxies' credentials, so every test and Journey variant starts its own
//! Proving ground on port 0 (ADRs 0062 and 0063).
//! Covers: story:2-80

use goodfetch_test_support::TestEnv;
use regex::Regex;
use rstest::rstest;
use serde_json::Value;

use crate::proving_ground::ProvingGround;

#[test]
fn serve_on_port_zero_first_prints_its_address_version_and_seed() {
    let proving_ground = ProvingGround::start(u64::MAX);

    let line: Value = serde_json::from_str(proving_ground.line()).expect("the line is JSON");

    let object = line.as_object().expect("the line is one JSON object");
    assert_eq!(
        object.keys().collect::<Vec<_>>(),
        [
            "address",
            "certificate_authority",
            "chain",
            "chain_accounts",
            "dns",
            "facilitator",
            "hosts",
            "network",
            "proxies",
            "proxy_credentials",
            "seed",
            "target",
            "udp",
            "version"
        ]
    );
    assert!(
        Regex::new(r"^127\.0\.0\.1:[1-9][0-9]*$")
            .unwrap()
            .is_match(line["address"].as_str().unwrap()),
        "{line}"
    );
    assert_eq!(line["seed"].as_u64(), Some(u64::MAX));
    assert!(
        Regex::new(r"^0\.0\.0\+[0-9a-f]{40}$")
            .unwrap()
            .is_match(line["version"].as_str().unwrap()),
        "{line}"
    );
}

/// Covers: story:2-82
#[test]
fn serve_first_prints_the_address_of_each_network_fixture() {
    let proving_ground = ProvingGround::start(311);

    let line: Value = serde_json::from_str(proving_ground.line()).expect("the line is JSON");

    let address = Regex::new(r"^127\.0\.0\.1:[1-9][0-9]*$").unwrap();
    let proxies = line["proxies"].as_object().expect("the proxies by name");
    assert_eq!(
        proxies.keys().collect::<Vec<_>>(),
        [
            "datacenter",
            "down",
            "isp",
            "limited",
            "mobile",
            "open",
            "open_tls",
            "refusing_tunnels",
            "residential",
            "socks5"
        ]
    );
    assert!(
        proxies
            .values()
            .chain([&line["dns"], &line["target"], &line["udp"]])
            .all(|fixture| fixture.as_str().is_some_and(|text| address.is_match(text))),
        "{line}"
    );
}

/// Covers: story:2-82
#[test]
fn network_fixtures_serves_the_fixtures_the_first_line_reported() {
    let proving_ground = ProvingGround::start(311);
    let line: Value = serde_json::from_str(proving_ground.line()).expect("the line is JSON");

    let served = proving_ground.control("/network-fixtures");

    assert_eq!(served.status, 200, "{}", served.body);
    assert_eq!(
        (&served.json()["proxies"], &served.json()["dns"]),
        (&line["proxies"], &line["dns"])
    );
}

/// Covers: story:2-82
#[test]
fn the_proxy_credentials_are_derived_from_the_seed() {
    let first = ProvingGround::start(311);
    let again = ProvingGround::start(311);
    let other = ProvingGround::start(312);

    let credentials = [&first, &again, &other].map(|proving_ground| {
        let line: Value = serde_json::from_str(proving_ground.line()).expect("the line is JSON");
        line["proxy_credentials"].clone()
    });

    assert_eq!(credentials[0], credentials[1]);
    assert_ne!(credentials[0], credentials[2]);
    assert!(credentials[0]["username"].is_string() && credentials[0]["password"].is_string());
}

#[test]
fn serve_first_prints_every_host_name_it_serves() {
    let proving_ground = ProvingGround::start(341);

    let line: Value = serde_json::from_str(proving_ground.line()).expect("the line is JSON");

    let hosts: Vec<&str> = line["hosts"]
        .as_array()
        .expect("the host names are a list")
        .iter()
        .map(|host| host.as_str().expect("a host name is a string"))
        .collect();
    assert!(hosts.contains(&"catalog.test"), "{line}");
    assert!(hosts.is_sorted(), "{line}");
}

#[test]
fn serve_first_prints_the_certificate_authority_it_serves_under() {
    let proving_ground = ProvingGround::start(341);

    let line: Value = serde_json::from_str(proving_ground.line()).expect("the line is JSON");

    assert_eq!(
        line["certificate_authority"].as_str(),
        Some(proving_ground.certificate_authority().as_str())
    );
}

#[test]
fn serve_accepts_bounded_workers_flag() {
    let mut args = goodfetch_test_support::serve_arguments(
        341,
        goodfetch_test_support::LOOPBACK_PORT_0,
        goodfetch_test_support::UNSHAPED,
    )
    .to_vec();
    args.extend(["--workers".to_owned(), "2".to_owned()]);

    let proving_ground = ProvingGround::start_with(&args);
    let answer = proving_ground.get(&proving_ground.url("catalog.test", "/catalog/1"));

    assert_eq!(answer.status, 200, "{}", answer.body);
}

#[test]
fn serve_rejects_zero_workers() {
    let mut args = goodfetch_test_support::serve_arguments(
        341,
        goodfetch_test_support::LOOPBACK_PORT_0,
        goodfetch_test_support::UNSHAPED,
    )
    .to_vec();
    args.extend(["--workers".to_owned(), "0".to_owned()]);

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_goodfetch-proving-ground"))
        .args(&args)
        .env_clear()
        .output()
        .expect("the Proving ground starts");

    assert!(
        !output.status.success(),
        "expected --workers 0 to fail, stdout={:?}, stderr={:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn serve_refuses_allow_reset_peer_on_online_copy() {
    let env = TestEnv::new();
    let config_path = env.folder().join("online.toml");
    std::fs::write(&config_path, "[klaro]\n").expect("write minimal online config");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_goodfetch-proving-ground"))
        .args([
            "serve",
            "--seed",
            "4741",
            "--copy",
            "online",
            "--online-config",
            &config_path.display().to_string(),
            "--address",
            goodfetch_test_support::LOOPBACK_PORT_0,
            "--network-profile",
            goodfetch_test_support::UNSHAPED,
            "--allow-reset-peer",
            "10.201.1.1",
        ])
        .env_clear()
        .output()
        .expect("the Proving ground starts");

    assert!(
        !output.status.success(),
        "expected --copy online --allow-reset-peer to fail, stdout={:?}, stderr={:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("the online copy takes no --allow-reset-peer"),
        "unexpected stderr: {stderr}"
    );
}

#[rstest]
#[case::ipv4_unspecified("0.0.0.0")]
#[case::ipv6_unspecified("::")]
#[case::ipv4_multicast("224.0.0.1")]
#[case::ipv4_broadcast("255.255.255.255")]
#[case::ipv4_mapped_unspecified("::ffff:0.0.0.0")]
#[case::ipv4_mapped_multicast("::ffff:224.0.0.1")]
#[case::ipv4_mapped_broadcast("::ffff:255.255.255.255")]
fn serve_refuses_invalid_allow_reset_peer_addresses(#[case] bad_ip: &str) {
    let mut args = goodfetch_test_support::serve_arguments(
        4741,
        goodfetch_test_support::LOOPBACK_PORT_0,
        goodfetch_test_support::UNSHAPED,
    )
    .to_vec();
    args.extend(["--allow-reset-peer".to_owned(), bad_ip.to_owned()]);

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_goodfetch-proving-ground"))
        .args(&args)
        .env_clear()
        .output()
        .expect("the Proving ground starts");

    assert!(
        !output.status.success(),
        "expected --allow-reset-peer {bad_ip} to fail, stdout={:?}, stderr={:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn serve_accepts_allow_reset_peer_on_local_copy_and_keeps_loopback_reset() {
    let mut args = goodfetch_test_support::serve_arguments(
        4741,
        goodfetch_test_support::LOOPBACK_PORT_0,
        goodfetch_test_support::UNSHAPED,
    )
    .to_vec();
    args.extend(["--allow-reset-peer".to_owned(), "10.201.1.1".to_owned()]);

    let proving_ground = ProvingGround::start_with(&args);
    let answer = proving_ground.get(&proving_ground.url("catalog.test", "/catalog/1"));
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_eq!(
        proving_ground.observations()["requests"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );

    let reset = proving_ground.reset_observations();
    assert_eq!(reset.status, 204, "{}", reset.body);
    assert_eq!(
        proving_ground.observations()["requests"]
            .as_array()
            .map(Vec::len),
        Some(0)
    );
}
