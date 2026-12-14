//! The DNS fixture `serve` starts on its own address (ADR 0067: rebinding
//! is tested against it, never a public rebinding service): an answer has a
//! TTL of 0 unless its name declares one, which its negative answers' SOA
//! carries too (ADR 0118's resolver cache); the host names the Proving
//! ground serves resolve to its address; a name under
//! `alternating.dns.test` answers the entries its labels declare (addresses,
//! `nx`, `servfail`) in turn, one per query, and one under `mixed.dns.test`
//! answers them all at once. The forward proxies resolve through the same
//! answers.
//! Covers: story:2-82

use std::net::IpAddr;

use rstest::rstest;
use serde_json::json;

use crate::clients::{self, DnsAnswer, RecordType};
use crate::proving_ground::ProvingGround;

const SEED: u64 = 311;

/// A public-looking address and a private one, as labels.
const ALTERNATING: &str = "93-184-215-14.127-0-0-1.alternating.dns.test";
const MIXED: &str = "93-184-215-14.127-0-0-1.mixed.dns.test";

fn address(text: &str) -> IpAddr {
    text.parse().expect("an address")
}

#[test]
fn a_host_name_the_proving_ground_serves_resolves_to_its_address() {
    let proving_ground = ProvingGround::start(SEED);

    let answer = clients::dns_query(&proving_ground.dns(), "1.catalog.test", RecordType::A);

    assert_eq!(
        answer,
        DnsAnswer {
            rcode: 0,
            answers: vec![(0, address("127.0.0.1"))],
            negative_ttl: None,
        }
    );
}

#[test]
fn a_name_nobody_declared_does_not_exist() {
    let proving_ground = ProvingGround::start(SEED);

    let answer = clients::dns_query(&proving_ground.dns(), "nowhere.test", RecordType::A);

    assert_eq!(
        answer,
        DnsAnswer {
            rcode: 3,
            answers: Vec::new(),
            negative_ttl: Some(0),
        }
    );
}

#[test]
fn an_alternating_name_answers_its_addresses_in_turn() {
    let proving_ground = ProvingGround::start(SEED);
    let dns = proving_ground.dns();

    let answers: Vec<_> = (0..4)
        .map(|_| clients::dns_query(&dns, ALTERNATING, RecordType::A).answers)
        .collect();

    assert_eq!(
        answers,
        [
            vec![(0, address("93.184.215.14"))],
            vec![(0, address("127.0.0.1"))],
            vec![(0, address("93.184.215.14"))],
            vec![(0, address("127.0.0.1"))],
        ]
    );
}

#[test]
fn a_mixed_name_answers_all_its_addresses_at_once() {
    let proving_ground = ProvingGround::start(SEED);

    let answer = clients::dns_query(&proving_ground.dns(), MIXED, RecordType::A);

    assert_eq!(
        answer.answers,
        [(0, address("93.184.215.14")), (0, address("127.0.0.1"))]
    );
}

#[test]
fn an_ipv6_label_answers_only_aaaa_queries() {
    let proving_ground = ProvingGround::start(SEED);
    let dns = proving_ground.dns();
    let name = "00000000000000000000ffff7f000001.127-0-0-1.mixed.dns.test";

    let answers = [
        clients::dns_query(&dns, name, RecordType::Aaaa).answers,
        clients::dns_query(&dns, name, RecordType::A).answers,
    ];

    assert_eq!(
        answers,
        [
            vec![(0, address("::ffff:127.0.0.1"))],
            vec![(0, address("127.0.0.1"))],
        ]
    );
}

#[test]
fn a_declared_ttl_is_the_ttl_of_every_answer() {
    let proving_ground = ProvingGround::start(SEED);

    let answer = clients::dns_query(
        &proving_ground.dns(),
        "ttl-300.93-184-215-14.127-0-0-1.mixed.dns.test",
        RecordType::A,
    );

    assert_eq!(
        answer.answers,
        [(300, address("93.184.215.14")), (300, address("127.0.0.1"))]
    );
}

#[rstest]
#[case::name_error("ttl-60.nx.mixed.dns.test", RecordType::A, 3)]
#[case::no_address_of_the_family("ttl-60.127-0-0-1.mixed.dns.test", RecordType::Aaaa, 0)]
fn a_negative_answer_carries_the_declared_ttl_in_its_soa(
    #[case] name: &str,
    #[case] record_type: RecordType,
    #[case] rcode: u8,
) {
    let proving_ground = ProvingGround::start(SEED);

    let answer = clients::dns_query(&proving_ground.dns(), name, record_type);

    assert_eq!(
        answer,
        DnsAnswer {
            rcode,
            answers: Vec::new(),
            negative_ttl: Some(60),
        }
    );
}

#[test]
fn an_alternating_name_answers_a_server_failure_a_name_error_and_its_address_in_their_turn() {
    let proving_ground = ProvingGround::start(SEED);
    let dns = proving_ground.dns();
    let name = "servfail.nx.127-0-0-1.alternating.dns.test";

    let answers: Vec<_> = (0..4)
        .map(|_| {
            let answer = clients::dns_query(&dns, name, RecordType::A);
            (answer.rcode, answer.answers)
        })
        .collect();

    assert_eq!(
        answers,
        [
            (2, Vec::new()),
            (3, Vec::new()),
            (0, vec![(0, address("127.0.0.1"))]),
            (2, Vec::new()),
        ]
    );
}

#[test]
fn a_proxy_resolves_an_alternating_name_anew_for_each_relay() {
    let proving_ground = ProvingGround::start(SEED);
    let target = proving_ground.target();
    let port = target.rsplit_once(':').expect("a port").1;
    let request =
        format!("GET http://{ALTERNATING}:{port}/ HTTP/1.1\r\nHost: {ALTERNATING}:{port}\r\n\r\n");

    let statuses = [
        clients::raw(&proving_ground.proxy("open"), request.as_bytes()).status(),
        clients::raw(&proving_ground.proxy("open"), request.as_bytes()).status(),
    ];

    let observations = proving_ground.observations();
    let outcomes: Vec<_> = observations["relays"]
        .as_array()
        .expect("relays")
        .iter()
        .map(|relay| json!([relay["destination"], relay["outcome"]]))
        .collect();
    assert_eq!(statuses, [403, 200]);
    assert_eq!(
        outcomes,
        [
            json!([format!("93.184.215.14:{port}"), "destination_prohibited"]),
            json!([target, "relayed"]),
        ]
    );
}

/// The connection record lists each query with the address it came from,
/// so a test sees which local address a resolver asked from (ADR 0044).
#[test]
fn each_query_is_recorded_with_the_address_it_came_from() {
    let proving_ground = ProvingGround::start(SEED);

    clients::dns_query(&proving_ground.dns(), "1.catalog.test", RecordType::Aaaa);
    let observations = proving_ground.observations();
    let queries: Vec<_> = observations["dns_queries"]
        .as_array()
        .expect("the record lists the DNS queries")
        .iter()
        .map(|query| {
            let source: std::net::SocketAddr = query["source"].as_str().unwrap().parse().unwrap();
            (
                query["name"].clone(),
                query["record_type"].clone(),
                source.ip(),
            )
        })
        .collect();

    assert_eq!(
        queries,
        [(json!("1.catalog.test"), json!("AAAA"), address("127.0.0.1"))]
    );
}

/// RFC 1035 section 4.2.2: the DNS fixture answers on TCP at the same
/// address as UDP, handling multiple length-prefixed queries on one
/// connection and recording each in the connection record.
#[test]
fn the_dns_fixture_answers_multiple_queries_on_one_tcp_connection_and_records_them() {
    let proving_ground = ProvingGround::start(SEED);

    let answers = clients::dns_queries_over_tcp(
        &proving_ground.dns(),
        &[(ALTERNATING, RecordType::A), (ALTERNATING, RecordType::A)],
    );

    assert_eq!(
        answers,
        [
            DnsAnswer {
                rcode: 0,
                answers: vec![(0, address("93.184.215.14"))],
                negative_ttl: None,
            },
            DnsAnswer {
                rcode: 0,
                answers: vec![(0, address("127.0.0.1"))],
                negative_ttl: None,
            },
        ]
    );
    let observations = proving_ground.observations();
    let recorded: Vec<_> = observations["dns_queries"]
        .as_array()
        .expect("the record lists the DNS queries")
        .iter()
        .map(|query| {
            let source: std::net::SocketAddr = query["source"].as_str().unwrap().parse().unwrap();
            (
                query["name"].clone(),
                query["record_type"].clone(),
                source.ip(),
            )
        })
        .collect();
    assert_eq!(
        recorded,
        [
            (json!(ALTERNATING), json!("A"), address("127.0.0.1")),
            (json!(ALTERNATING), json!("A"), address("127.0.0.1")),
        ]
    );
}

#[test]
fn drop_dns_test_silently_drops_udp_and_tcp_queries_while_standard_hosts_resolve_immediately() {
    use std::time::Duration;

    let proving_ground = ProvingGround::start(SEED);
    let dns = proving_ground.dns();

    assert_eq!(
        clients::dns_query_within(
            &dns,
            "drop-dns.test",
            RecordType::A,
            Duration::from_millis(200)
        ),
        None,
        "drop-dns.test must drop UDP queries without replying"
    );
    assert_eq!(
        clients::dns_query_tcp_within(
            &dns,
            "drop-dns.test",
            RecordType::A,
            Duration::from_millis(200),
        ),
        None,
        "drop-dns.test must drop TCP queries without replying"
    );

    // Every standard Proving ground hostname continues resolving deterministically.
    for host in [
        "1.catalog.test",
        "scale.test",
        "1.bombs.test",
        "dos.test",
        "slowloris.dos.test",
        "stalled-chunked.dos.test",
        "minified.dos.test",
        "robots.dos.test",
    ] {
        let answer = clients::dns_query(&dns, host, RecordType::A);
        assert_eq!(
            answer,
            DnsAnswer {
                rcode: 0,
                answers: vec![(0, address("127.0.0.1"))],
                negative_ttl: None,
            },
            "{host} must resolve deterministically to 127.0.0.1"
        );
    }

    let observations = proving_ground.observations();
    let dropped_recorded = observations["dns_queries"]
        .as_array()
        .expect("dns_queries array")
        .iter()
        .filter(|query| query["name"] == "drop-dns.test")
        .count();
    assert_eq!(
        dropped_recorded, 2,
        "both dropped UDP and TCP queries to drop-dns.test must be recorded"
    );
}

#[test]
fn slow_drop_dns_delays_asynchronously_without_blocking_standard_host_resolution() {
    use std::sync::mpsc;
    use std::time::Duration;

    let proving_ground = ProvingGround::start(SEED);
    let dns = proving_ground.dns();
    let slow_dns = dns.clone();
    let (slow_done_tx, slow_done_rx) = mpsc::channel();

    // Launch a delayed query over UDP in the background, synchronize on its
    // arrival in observations, then resolve a standard Proving ground hostname
    // on the same DNS server before the delayed query finishes. Exact timing
    // is verified deterministically on a paused virtual clock in `dns::tests`.
    let slow_handle = std::thread::spawn(move || {
        let answer = clients::dns_query(&slow_dns, "slow.drop-dns.test", RecordType::A);
        let _ = slow_done_tx.send(());
        answer
    });

    // Wait for the DNS server to record the delayed query before sending the
    // immediate query (bounded synchronization, no fixed blind sleep).
    let mut observed_slow = false;
    for _ in 0..200 {
        let queries = proving_ground.observations()["dns_queries"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if queries.iter().any(|q| q["name"] == "slow.drop-dns.test") {
            observed_slow = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        observed_slow,
        "slow.drop-dns.test query must arrive at DNS fixture"
    );

    let fast_answer = clients::dns_query(&dns, "1.catalog.test", RecordType::A);
    let slow_finished_before_fast = slow_done_rx.try_recv().is_ok();
    assert_eq!(
        fast_answer,
        DnsAnswer {
            rcode: 0,
            answers: vec![(0, address("127.0.0.1"))],
            negative_ttl: None,
        }
    );
    assert!(
        !slow_finished_before_fast,
        "1.catalog.test must resolve before slow.drop-dns.test finishes"
    );

    let slow_answer = slow_handle.join().expect("slow query thread finished");
    assert_eq!(
        slow_answer,
        DnsAnswer {
            rcode: 0,
            answers: vec![(0, address("127.0.0.1"))],
            negative_ttl: None,
        }
    );
}
