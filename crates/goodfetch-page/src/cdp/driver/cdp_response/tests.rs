//! How a response the browser reports is read: its headers, its declared
//! length, and whether its body broke off, after a failure or once the
//! browser reported its load finished (NEW-2, #1732: the pinned Chromium
//! can finish a load whose body broke off, with no bytes counted, when the
//! network's failure reached its interception only after the response went
//! on).

use std::collections::BTreeMap;

use goodfetch_cdp::generated::fetch::HeaderEntry;
use goodfetch_cdp::generated::network;
use goodfetch_cdp::generated::security::SecurityState;
use goodfetch_engine::net_error::NetError;
use rstest::rstest;

use super::{
    coded, cut_after_sent_on, cut_by, cut_though_finished, declared_length, from_the_network,
    header_encoded_bytes, headers_of_list, paused_headers, short_of_declared,
};

fn entry(name: &str, value: &str) -> HeaderEntry {
    HeaderEntry {
        name: name.to_owned(),
        value: value.to_owned(),
    }
}

/// A paused response's repeated header keeps each of its values, on lines
/// of their own as the Network domain gives them, so a route's `fetch`
/// shows the same headers as the navigation and `page.request` do.
#[test]
fn a_repeated_header_of_a_paused_response_keeps_each_value_on_its_own_line() {
    let entries = [
        entry("Set-Cookie", "a=1"),
        entry("Content-Type", "text/html"),
        entry("set-cookie", "b=2"),
    ];

    assert_eq!(
        paused_headers(&entries),
        BTreeMap::from([
            ("content-type".to_owned(), "text/html".to_owned()),
            ("set-cookie".to_owned(), "a=1\nb=2".to_owned()),
        ])
    );
}

#[rstest]
#[case::declared("410", Some(410))]
#[case::padded(" 410 ", Some(410))]
#[case::not_a_number("ten", None)]
#[case::declared_twice("410\n410", None)]
fn a_content_length_is_read_as_its_number(#[case] value: &str, #[case] expected: Option<u64>) {
    let headers = BTreeMap::from([("content-length".to_owned(), value.to_owned())]);

    assert_eq!(declared_length(&headers), expected);
}

#[test]
fn a_response_with_no_content_length_declares_none() {
    assert_eq!(declared_length(&BTreeMap::new()), None);
}

/// A network error after the response arrived cuts its body, but the
/// browser's own cancel and a content coding that failed to decode (ADR
/// 0118's #699 note).
#[rstest]
#[case::length_mismatch("net::ERR_CONTENT_LENGTH_MISMATCH", true)]
#[case::incomplete_chunked("net::ERR_INCOMPLETE_CHUNKED_ENCODING", true)]
#[case::http2_stream("net::ERR_HTTP2_PROTOCOL_ERROR", true)]
#[case::connection_reset("net::ERR_CONNECTION_RESET", true)]
#[case::the_browsers_cancel("net::ERR_ABORTED", false)]
#[case::decoding_failed("net::ERR_CONTENT_DECODING_FAILED", false)]
#[case::zstd_window_too_big("net::ERR_ZSTD_WINDOW_SIZE_TOO_BIG", false)]
fn a_failure_after_the_response_cuts_its_body_unless_cancelled_or_undecodable(
    #[case] error: &str,
    #[case] cut: bool,
) {
    assert_eq!(cut_by(&NetError::of(error)), cut);
}

/// A network error after the engine read a response and sent it on to its
/// own page cuts the body it read, the browser's cancel included: the
/// browser cancels such a load when it turns the page's copy into a
/// download. Only a content coding that failed to decode does not.
#[rstest]
#[case::length_mismatch("net::ERR_CONTENT_LENGTH_MISMATCH", true)]
#[case::connection_reset("net::ERR_CONNECTION_RESET", true)]
#[case::the_browsers_cancel("net::ERR_ABORTED", true)]
#[case::decoding_failed("net::ERR_CONTENT_DECODING_FAILED", false)]
#[case::zstd_window_too_big("net::ERR_ZSTD_WINDOW_SIZE_TOO_BIG", false)]
fn a_failure_after_a_response_sent_on_cuts_its_body_unless_undecodable(
    #[case] error: &str,
    #[case] cut: bool,
) {
    assert_eq!(cut_after_sent_on(&NetError::of(error)), cut);
}

/// A load from the network the browser finished with no bytes counted is
/// cut, whatever its body's framing or content coding, which the rule
/// never reads: the network finishes a load it read whole only once it
/// told the browser so, so the failure of this one was lost on the way
/// (#1732).
#[test]
fn a_load_from_the_network_finished_with_no_bytes_counted_is_cut() {
    assert!(cut_though_finished(None, 200, true, 0.0));
}

#[rstest]
#[case::counted_by_the_network(None, 200, true, 475.0)]
#[case::from_the_cache_whole(None, 200, false, 0.0)]
#[case::a_head_request(Some("HEAD"), 200, true, 0.0)]
#[case::a_response_with_no_body(None, 204, true, 0.0)]
fn a_load_finished_whole_is_never_cut(
    #[case] method: Option<&str>,
    #[case] status: u16,
    #[case] from_the_network: bool,
    #[case] encoded: f64,
) {
    assert!(!cut_though_finished(
        method,
        status,
        from_the_network,
        encoded
    ));
}

#[rstest]
#[case::absent(None, false)]
#[case::empty(Some(""), false)]
#[case::whitespace(Some(" , "), false)]
#[case::identity(Some("identity"), false)]
#[case::identity_mixed_case(Some(" IDENTITY "), false)]
#[case::repeated_identity(Some("identity\nidentity"), false)]
#[case::gzip(Some("gzip"), true)]
#[case::stacked_with_identity(Some("identity, gzip"), true)]
fn content_encoding_treats_identity_and_empty_as_uncoded(
    #[case] value: Option<&str>,
    #[case] expected: bool,
) {
    let headers = value
        .map(|value| BTreeMap::from([("content-encoding".to_owned(), value.to_owned())]))
        .unwrap_or_default();
    assert_eq!(coded(&headers), expected);
}

#[test]
fn short_of_declared_agrees_across_identity_empty_coding_and_repeated_length() {
    let identity = headers_of_list(&[
        ("Content-Encoding".to_owned(), "identity".to_owned()),
        ("Content-Length".to_owned(), "10".to_owned()),
    ]);
    assert!(short_of_declared(Some("GET"), 200, &identity, 5));
    assert!(!short_of_declared(Some("GET"), 200, &identity, 10));
    assert!(!short_of_declared(Some("HEAD"), 200, &identity, 0));
    assert!(!short_of_declared(Some("GET"), 204, &identity, 0));

    let empty_coding = headers_of_list(&[
        ("Content-Encoding".to_owned(), String::new()),
        ("Content-Length".to_owned(), "10".to_owned()),
    ]);
    assert!(short_of_declared(Some("GET"), 200, &empty_coding, 5));

    let repeated_length = headers_of_list(&[
        ("Content-Length".to_owned(), "10".to_owned()),
        ("Content-Length".to_owned(), "10".to_owned()),
    ]);
    assert_eq!(declared_length(&repeated_length), None);
    assert!(!short_of_declared(Some("GET"), 200, &repeated_length, 5));
}

#[test]
fn header_encoded_bytes_prefers_encoded_data_length_and_falls_back_to_headers_text() {
    let mut response = network::Response {
        url: "http://example.test/".to_owned(),
        status: 200,
        status_text: "OK".to_owned(),
        headers: serde_json::Map::new(),
        headers_text: Some("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_owned()),
        mime_type: "text/plain".to_owned(),
        charset: String::new(),
        request_headers: None,
        request_headers_text: None,
        connection_reused: false,
        connection_id: 1.0,
        remote_ip_address: None,
        remote_port: None,
        from_disk_cache: None,
        from_service_worker: None,
        from_prefetch_cache: None,
        from_early_hints: None,
        service_worker_router_info: None,
        encoded_data_length: 92.0,
        timing: None,
        service_worker_response_source: None,
        response_time: None,
        cache_storage_cache_name: None,
        protocol: None,
        alternate_protocol_usage: None,
        security_state: SecurityState::Neutral,
        security_details: None,
    };
    assert_eq!(header_encoded_bytes(&response), 92);

    response.encoded_data_length = 0.0;
    assert_eq!(header_encoded_bytes(&response), 47);

    response.headers_text = None;
    assert_eq!(header_encoded_bytes(&response), 0);
}

#[test]
fn from_the_network_requires_positive_transport_evidence_and_excludes_local_fulfill_and_hsts() {
    let base_response = || network::Response {
        url: "https://example.test/page".to_owned(),
        status: 200,
        status_text: "OK".to_owned(),
        headers: serde_json::Map::new(),
        headers_text: None,
        mime_type: "text/html".to_owned(),
        charset: "utf-8".to_owned(),
        request_headers: None,
        request_headers_text: None,
        connection_reused: false,
        connection_id: 0.0,
        remote_ip_address: None,
        remote_port: None,
        from_disk_cache: None,
        from_service_worker: None,
        from_prefetch_cache: None,
        from_early_hints: None,
        service_worker_router_info: None,
        encoded_data_length: 0.0,
        timing: None,
        service_worker_response_source: None,
        response_time: None,
        cache_storage_cache_name: None,
        protocol: None,
        alternate_protocol_usage: None,
        security_state: SecurityState::Neutral,
        security_details: None,
    };

    // Local `Fetch.fulfillRequest` / HSTS internal 307: no connectionId, no reused socket,
    // no remote peer, even when synthetic encodedDataLength or ResourceTiming is present.
    let mut local_fulfill = base_response();
    local_fulfill.encoded_data_length = 128.0;
    local_fulfill.timing = Some(network::ResourceTiming {
        request_time: 1.0,
        proxy_start: -1.0,
        proxy_end: -1.0,
        dns_start: -1.0,
        dns_end: -1.0,
        connect_start: -1.0,
        connect_end: -1.0,
        ssl_start: -1.0,
        ssl_end: -1.0,
        worker_start: -1.0,
        worker_ready: -1.0,
        worker_fetch_start: -1.0,
        worker_respond_with_settled: -1.0,
        worker_router_evaluation_start: None,
        worker_cache_lookup_start: None,
        send_start: 0.1,
        send_end: 0.2,
        push_start: 0.0,
        push_end: 0.0,
        receive_headers_start: 0.3,
        receive_headers_end: 0.4,
    });
    assert!(!from_the_network(&local_fulfill));

    let mut hsts_redirect = base_response();
    hsts_redirect.url = "http://example.test/page".to_owned();
    hsts_redirect.status = 307;
    assert!(!from_the_network(&hsts_redirect));

    // Positive transport evidence marks genuine HTTP(S) network responses.
    let mut with_conn_id = base_response();
    with_conn_id.connection_id = 1.0;
    assert!(from_the_network(&with_conn_id));

    let mut with_remote_ip = base_response();
    with_remote_ip.remote_ip_address = Some("127.0.0.1".to_owned());
    assert!(from_the_network(&with_remote_ip));

    let mut with_remote_port = base_response();
    with_remote_port.remote_port = Some(443);
    assert!(from_the_network(&with_remote_port));

    let mut with_reused = base_response();
    with_reused.connection_reused = true;
    assert!(from_the_network(&with_reused));

    // Cache, service worker, empty remote IP, NaN connectionId, and non-HTTP(S) stay false.
    let mut cached = with_conn_id.clone();
    cached.from_disk_cache = Some(true);
    assert!(!from_the_network(&cached));

    let mut sw = with_conn_id.clone();
    sw.from_service_worker = Some(true);
    assert!(!from_the_network(&sw));

    let mut prefetch = with_conn_id.clone();
    prefetch.from_prefetch_cache = Some(true);
    assert!(!from_the_network(&prefetch));

    let mut data_url = with_conn_id.clone();
    data_url.url = "data:text/html,hi".to_owned();
    assert!(!from_the_network(&data_url));

    let mut empty_ip = base_response();
    empty_ip.remote_ip_address = Some(String::new());
    empty_ip.connection_id = f64::NAN;
    assert!(!from_the_network(&empty_ip));
}
