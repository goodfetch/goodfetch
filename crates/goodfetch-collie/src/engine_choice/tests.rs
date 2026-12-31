//! The remote Daemon addresses a connection takes; the ones it refuses are
//! read through `connect()` (`tests/it/sdk/engine_choice.rs`).

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};

use goodfetch_collie_client::transport::{Endpoint, ExposedDaemon, ExposedHost};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use rstest::rstest;

use super::{EngineChoice, Reach, RemoteDaemon, reach};

#[rstest]
#[case::ipv4("ws://127.0.0.1:7878", "127.0.0.1:7878", "127.0.0.1:7878")]
#[case::trailing_slash("ws://127.0.0.1:7878/", "127.0.0.1:7878", "127.0.0.1:7878")]
#[case::other_loopback("ws://127.1.2.3:7878", "127.1.2.3:7878", "127.1.2.3:7878")]
#[case::localhost("ws://localhost:7878", "127.0.0.1:7878", "localhost:7878")]
#[case::localhost_in_capitals("ws://LocalHost:7878", "127.0.0.1:7878", "localhost:7878")]
#[case::ipv6("ws://[::1]:7878", "[::1]:7878", "[::1]:7878")]
fn a_loopback_ws_url_with_a_port_names_its_address(
    #[case] url: &str,
    #[case] address: &str,
    #[case] authority: &str,
) {
    let chosen = reach(
        EngineChoice::Remote(RemoteDaemon::new(url, "token")),
        &BTreeMap::new(),
        None,
        Product::Collie,
        &ProductVersion::parse("1.0.0").unwrap(),
    );

    let Ok(Reach::Daemon(daemon)) = chosen else {
        panic!("{url} reaches no Daemon");
    };
    let parsed: SocketAddr = address.parse().unwrap();
    assert_eq!(
        daemon.endpoint(),
        Endpoint::Exposed(ExposedDaemon {
            host: ExposedHost::Ip(parsed.ip()),
            port: parsed.port(),
            authority: authority.to_owned(),
            tls: false,
            ca_file: None,
        })
    );
}

#[rstest]
#[case::bare_host("wss://Daemon.Example", "daemon.example", 443, "daemon.example")]
#[case::explicit_443("wss://daemon.example:443/", "daemon.example", 443, "daemon.example")]
#[case::custom_port(
    "wss://daemon.example:8443",
    "daemon.example",
    8443,
    "daemon.example:8443"
)]
#[case::ipv4("wss://127.0.0.1:8443", "127.0.0.1", 8443, "127.0.0.1:8443")]
#[case::ipv6_default("wss://[::1]", "::1", 443, "[::1]")]
#[case::ipv6_port("wss://[::1]:8443", "::1", 8443, "[::1]:8443")]
fn a_wss_url_defaults_port_443_and_sets_tls(
    #[case] url: &str,
    #[case] host: &str,
    #[case] port: u16,
    #[case] authority: &str,
) {
    let chosen = reach(
        EngineChoice::Remote(RemoteDaemon::new(url, "token")),
        &BTreeMap::new(),
        None,
        Product::Collie,
        &ProductVersion::parse("1.0.0").unwrap(),
    );

    let Ok(Reach::Daemon(daemon)) = chosen else {
        panic!("{url} reaches no Daemon");
    };
    let expected_host = match host.parse::<IpAddr>() {
        Ok(ip) => ExposedHost::Ip(ip),
        Err(_) => ExposedHost::Name(host.to_owned()),
    };
    assert_eq!(
        daemon.endpoint(),
        Endpoint::Exposed(ExposedDaemon {
            host: expected_host,
            port,
            authority: authority.to_owned(),
            tls: true,
            ca_file: None,
        })
    );
}

#[test]
fn a_remote_daemons_debug_output_shows_neither_its_url_nor_its_token() {
    let shown = format!(
        "{:?}",
        RemoteDaemon::new("ws://user:url-secret@127.0.0.1:1", "token-secret")
    );

    assert!(!shown.contains("secret"), "{shown}");
}
