//! Opt-in `--benchmark-observations` mode, unconditional `TCP_NODELAY` wire
//! compatibility across HTTP/1.1, HTTP/2, and WebSocket, exact counts past
//! 200,000 requests, and fail-closed rejection by conformance/validation
//! readers (#4689).
#![expect(
    clippy::disallowed_types,
    reason = "the test opens direct loopback TCP sockets to drive high-rate HTTP/1.1 and WebSocket exchanges"
)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;

use goodfetch_test_support::{
    LOOPBACK_PORT_0, Observations, ROUTES, ReceivedRequests, UNSHAPED, serve_arguments,
};
use serde_json::{Value, json};

use crate::clients::{self, Http2Settings};
use crate::proving_ground::{ProvingGround, submission};

const SEED: u64 = 4689;

const HTTP2: Http2Settings = Http2Settings {
    initial_window_size: 1_048_576,
    initial_connection_window_size: 2_097_152,
    max_concurrent_streams: 77,
    header_table_size: 8192,
};

fn benchmark_args(extra: &[&str]) -> Vec<String> {
    let mut args = serve_arguments(SEED, LOOPBACK_PORT_0, UNSHAPED).to_vec();
    args.push("--benchmark-observations".to_owned());
    args.extend(extra.iter().map(|arg| (*arg).to_owned()));
    args
}

fn open_websocket(proving_ground: &ProvingGround) -> String {
    let mut stream =
        TcpStream::connect(proving_ground.address()).expect("the Proving ground accepts");
    write!(
        stream,
        "GET /socket HTTP/1.1\r\n\
         Host: 1.live.test:{}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n",
        proving_ground.port()
    )
    .expect("websocket handshake sent");
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).expect("head line readable");
        if line == "\r\n" || line.is_empty() {
            return head;
        }
        head.push_str(&line);
    }
}

/// Sends `total` HTTP/1.1 keep-alive pipelined requests on a single TCP
/// connection to `address` for `host` and `path`, verifying every response has
/// `200 OK` and draining every response body.
fn drive_pipelined_requests(address: &str, host: &str, path: &str, total: usize) {
    const BATCH: usize = 64;

    let mut stream = TcpStream::connect(address).expect("connect to proving ground");
    stream.set_nodelay(true).expect("enable TCP_NODELAY");
    let single = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: keep-alive\r\n\r\n");
    let mut reader = BufReader::with_capacity(64 * 1024, stream.try_clone().expect("clone stream"));

    let mut remaining = total;
    let mut batch_buf = Vec::with_capacity(single.len() * BATCH);
    let mut line = String::new();
    let mut drain_buf = Vec::new();

    while remaining > 0 {
        let count = remaining.min(BATCH);
        batch_buf.clear();
        for _ in 0..count {
            batch_buf.extend_from_slice(single.as_bytes());
        }
        stream.write_all(&batch_buf).expect("write pipelined batch");

        for _ in 0..count {
            line.clear();
            reader.read_line(&mut line).expect("read status line");
            assert!(
                line.starts_with("HTTP/1.1 200"),
                "expected HTTP/1.1 200, got {line:?}"
            );
            let mut content_length: usize = 0;
            loop {
                line.clear();
                reader.read_line(&mut line).expect("read header line");
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse().expect("numeric content-length");
                }
            }
            drain_buf.resize(content_length, 0);
            reader.read_exact(&mut drain_buf).expect("read body");
        }

        remaining -= count;
    }
}

fn is_hex64(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

#[test]
fn default_mode_preserves_full_wire_capture_across_http1_http2_and_websocket() {
    let proving_ground = ProvingGround::start(SEED);

    // HTTP/1.1
    let http1 = clients::raw(
        proving_ground.address(),
        b"GET /catalog/1 HTTP/1.1\r\nHost: catalog.test\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(http1.status(), 200);

    // HTTP/2 over TLS
    let config = clients::trusting(&proving_ground.certificate_authority(), &["h2"]);
    let http2_answers = clients::http2(
        proving_ground.address(),
        "1.catalog.test",
        config,
        &HTTP2,
        &["/catalog/1"],
        &[],
    );
    assert_eq!(http2_answers.len(), 1);
    assert_eq!(http2_answers[0].status, 200);

    // WebSocket upgrade
    let ws_head = open_websocket(&proving_ground);
    assert!(ws_head.starts_with("HTTP/1.1 101"), "{ws_head}");

    let observations = proving_ground.observations();
    assert!(
        observations.get("mode").is_none(),
        "default mode must remain wire-compatible without benchmark_counters tag: {observations}"
    );
    let received =
        ReceivedRequests::read(&observations).expect("default mode parses via ReceivedRequests");
    let requests: Vec<_> = received.every().collect();
    assert_eq!(requests.len(), 3, "{observations}");
    assert_eq!(requests[0].protocol, "http/1.1");
    assert_eq!(requests[1].protocol, "h2");
    assert!(requests[1].tls.is_some(), "full mode keeps TLS ClientHello");
    assert!(
        requests[1].http2.is_some(),
        "full mode keeps HTTP/2 settings"
    );
    assert_eq!(requests[2].kind, "websocket");
}

#[test]
fn benchmark_observations_tags_mode_tracks_counters_and_resets() {
    let proving_ground = ProvingGround::start_with(&benchmark_args(&[]));

    // Control request must not be observed.
    let _ = proving_ground.tasks();

    // HTTP/1.1 200 + 404 + /robots.txt on catalog.test
    let ok = clients::raw(
        proving_ground.address(),
        b"GET /catalog/1 HTTP/1.1\r\nHost: catalog.test\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(ok.status(), 200);
    let missing = clients::raw(
        proving_ground.address(),
        b"GET /no-such-page HTTP/1.1\r\nHost: catalog.test\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(missing.status(), 404);
    let robots = clients::raw(
        proving_ground.address(),
        b"GET /robots.txt HTTP/1.1\r\nHost: catalog.test\r\nConnection: close\r\n\r\n",
    );
    assert!(robots.status() == 200 || robots.status() == 404);

    // HTTP/2 over TLS on task host 1.catalog.test
    let config = clients::trusting(&proving_ground.certificate_authority(), &["h2"]);
    let h2_answers = clients::http2(
        proving_ground.address(),
        "1.catalog.test",
        config,
        &HTTP2,
        &["/catalog/1"],
        &[],
    );
    assert_eq!(h2_answers[0].status, 200);

    // WebSocket upgrade on 1.live.test
    let ws_head = open_websocket(&proving_ground);
    assert!(ws_head.starts_with("HTTP/1.1 101"), "{ws_head}");

    let answer = proving_ground.control(ROUTES.observations);
    assert_eq!(answer.status, 200, "{}", answer.body);
    let observations = answer.json();

    assert_eq!(observations["mode"], "benchmark_counters", "{observations}");
    assert!(
        observations.get("requests").is_none(),
        "benchmark_counters mode must omit per-request arrays: {observations}"
    );
    assert_eq!(observations["total_requests"], 5, "{observations}");
    assert!(is_hex64(&observations["rolling_digest"]), "{observations}");
    assert_ne!(
        observations["rolling_digest"],
        "0000000000000000000000000000000000000000000000000000000000000000"
    );

    let catalog = &observations["hosts"]["catalog.test"];
    assert_eq!(catalog["requests"], 3, "{catalog}");
    assert_eq!(catalog["case_requests"], 2, "{catalog}");
    assert_eq!(catalog["statuses"]["200"], 1, "{catalog}");
    assert!(
        catalog["bytes"]["received"].as_u64().unwrap() > 0,
        "{catalog}"
    );
    assert!(catalog["bytes"]["sent"].as_u64().unwrap() > 0, "{catalog}");
    assert!(is_hex64(&catalog["rolling_digest"]), "{catalog}");

    let task_host = &observations["hosts"]["1.catalog.test"];
    assert_eq!(task_host["requests"], 1, "{task_host}");
    assert_eq!(task_host["statuses"]["200"], 1, "{task_host}");
    assert_eq!(
        observations["tasks"]["catalog/1"]["requests"], 1,
        "{observations}"
    );

    let live_host = &observations["hosts"]["1.live.test"];
    assert_eq!(live_host["requests"], 1, "{live_host}");
    assert_eq!(live_host["statuses"]["101"], 1, "{live_host}");

    assert_eq!(
        proving_ground.control("/request-count").json(),
        json!({ "requests": 5 })
    );
    assert_eq!(
        proving_ground
            .control("/requests-of-the-case?host=catalog.test")
            .json(),
        json!({ "requests": 2 })
    );

    let reset = clients::raw(
        proving_ground.address(),
        format!(
            "POST /observations/reset HTTP/1.1\r\nHost: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            proving_ground.address()
        )
        .as_bytes(),
    );
    assert_eq!(reset.status(), 204);
    let after_reset = proving_ground.control(ROUTES.observations).json();
    assert_eq!(after_reset["mode"], "benchmark_counters");
    assert_eq!(after_reset["total_requests"], 0);
    assert_eq!(after_reset["hosts"], json!({}));
    assert_eq!(after_reset["tasks"], json!({}));
    assert_eq!(
        after_reset["rolling_digest"],
        "0000000000000000000000000000000000000000000000000000000000000000"
    );
}

#[test]
fn benchmark_observations_fails_closed_for_conformance_validators_and_oracle() {
    let proving_ground = ProvingGround::start_with(&benchmark_args(&[]));
    let ok = clients::raw(
        proving_ground.address(),
        b"GET /catalog/1 HTTP/1.1\r\nHost: catalog.test\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(ok.status(), 200);

    let observations = proving_ground.control(ROUTES.observations).json();
    assert_eq!(observations["mode"], "benchmark_counters");

    // Conformance / validator readers MUST fail closed on benchmark_counters.
    let err = ReceivedRequests::read(&observations)
        .expect_err("ReceivedRequests::read must fail closed on benchmark_counters");
    assert!(
        err.to_string().contains("benchmark_counters"),
        "expected mode-guard diagnostic, got: {err}"
    );

    // Even if an empty requests array were injected alongside benchmark_counters,
    // ReceivedRequests::read must still fail closed rather than treating it as empty traffic.
    let mut spoofed = observations.clone();
    spoofed["requests"] = json!([]);
    let spoofed_err = ReceivedRequests::read(&spoofed).expect_err(
        "mode guard must reject benchmark_counters even when requests array is present",
    );
    assert!(
        spoofed_err.to_string().contains("benchmark_counters"),
        "expected mode-guard diagnostic, got: {spoofed_err}"
    );

    // Full Observations format decoder also fails closed.
    assert!(
        serde_json::from_value::<Observations>(observations).is_err(),
        "full Observations format must reject benchmark_counters payload"
    );

    // Oracle endpoint fails closed in benchmark_counters mode.
    let oracle_reply = proving_ground.submit(&submission("catalog/1", "success", &[]));
    assert_eq!(oracle_reply.status, 409, "{}", oracle_reply.body);
    assert_eq!(
        oracle_reply.json()["error"],
        "oracle_requires_full_observations"
    );
}

#[test]
fn benchmark_observations_stays_exact_past_200_000_requests_against_real_binary() {
    const WORKERS: usize = 8;
    const PER_WORKER_CATALOG: usize = 25_008; // 8 * 25_008 = 200_064 (> 200,000)
    const TOTAL_CATALOG: u64 = (WORKERS * PER_WORKER_CATALOG) as u64;
    const TOTAL_TASK_HOST: usize = 64;
    const TOTAL_ALL: u64 = TOTAL_CATALOG + TOTAL_TASK_HOST as u64;

    let proving_ground = ProvingGround::start_with(&benchmark_args(&["--workers", "4"]));
    let address = proving_ground.address().to_owned();

    let runtime = goodfetch_runtime::multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("client runtime builds");
    runtime.block_on(async {
        let tracker = tokio_util::task::TaskTracker::new();
        for _ in 0..WORKERS {
            let addr = address.clone();
            tracker.spawn_blocking(move || {
                drive_pipelined_requests(&addr, "catalog.test", "/catalog/1", PER_WORKER_CATALOG);
            });
        }
        let task_addr = address.clone();
        tracker.spawn_blocking(move || {
            drive_pipelined_requests(&task_addr, "1.catalog.test", "/catalog/1", TOTAL_TASK_HOST);
        });
        tracker.close();
        tracker.wait().await;
    });

    let observations = proving_ground.control(ROUTES.observations).json();
    assert_eq!(observations["mode"], "benchmark_counters");
    assert!(observations.get("requests").is_none());
    assert_eq!(observations["total_requests"], TOTAL_ALL, "{observations}");
    assert_eq!(
        observations["hosts"]["catalog.test"]["requests"], TOTAL_CATALOG,
        "{observations}"
    );
    assert_eq!(
        observations["hosts"]["catalog.test"]["case_requests"], TOTAL_CATALOG,
        "{observations}"
    );
    assert_eq!(
        observations["hosts"]["catalog.test"]["statuses"]["200"], TOTAL_CATALOG,
        "{observations}"
    );
    assert_eq!(
        observations["hosts"]["1.catalog.test"]["requests"], TOTAL_TASK_HOST as u64,
        "{observations}"
    );
    assert_eq!(
        observations["hosts"]["1.catalog.test"]["statuses"]["200"], TOTAL_TASK_HOST as u64,
        "{observations}"
    );
    assert_eq!(
        observations["tasks"]["catalog/1"]["requests"], TOTAL_TASK_HOST as u64,
        "{observations}"
    );
    assert!(is_hex64(&observations["rolling_digest"]), "{observations}");
    assert_ne!(
        observations["rolling_digest"],
        "0000000000000000000000000000000000000000000000000000000000000000"
    );
    assert_eq!(
        proving_ground.control("/request-count").json(),
        json!({ "requests": TOTAL_ALL })
    );
    assert_eq!(
        proving_ground
            .control("/requests-of-the-case?host=catalog.test")
            .json(),
        json!({ "requests": TOTAL_CATALOG })
    );
}
