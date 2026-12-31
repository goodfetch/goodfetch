//! Layer 1 HTTP fetch bricks exercising Foxhound's real `goodfetch-fetch-tier`
//! crate (`HyperTransport` + `goodfetch_fetch_tier::fetch` driver + content
//! coding decompression + ADR 0119 charset decoding) against a real loopback
//! HTTP/1.1 server rather than raw hyper/flate2/zstd calls (Spec #4663 /
//! Ticket #4707).
//!
//! Run smoke check:
//!   `cargo run -p goodfetch-fetch-tier --example bench_fetch_tier_bricks -- --smoke`
//! Run full workload:
//!   `cargo run --release -p goodfetch-fetch-tier --example bench_fetch_tier_bricks`

#![expect(
    clippy::disallowed_methods,
    reason = "on-demand benchmark harness measures wall-clock Instant and spawns a local loopback HTTP test server (ADR 0071)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "on-demand benchmark harness binds a local TcpListener on 127.0.0.1:0 (ADR 0060)"
)]
#![expect(
    clippy::print_stdout,
    reason = "on-demand benchmark prints one JSON result object to stdout"
)]

use std::convert::Infallible;
use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use flate2::Compression;
use flate2::write::GzEncoder;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::dns::{HostMapping, ResolverSource};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::happy_eyeballs::Delays;
use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::tls::{CertificateExceptions, Trust};
use goodfetch_fetch_tier::{
    FetchBounds, Hop, HyperTransport, Transport, TransportConfig, fetch, sniff,
};
use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_FIRST_BYTE, TIMEOUT_NAVIGATION};
use http::{HeaderValue, Request, Response, StatusCode, header};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use url::Url;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const BENCH_HOST: &str = "fetch-bricks.l1-dev.invalid";

struct Specimens {
    plain_utf8: Bytes,
    gzip_utf8: Bytes,
    zstd_utf8: Bytes,
    win1252_html: Bytes,
}

impl Specimens {
    fn build() -> Self {
        let mut html = String::from(
            "<!DOCTYPE html><html lang=\"fr\"><head><meta charset=\"utf-8\">\
             <title>Fetch Tier Brick</title></head><body><main><h1>Café &amp; Books</h1>",
        );
        for i in 0..96 {
            html.push_str("<p>Le café de la gare — article ");
            html.push_str(&i.to_string());
            html.push_str(" with realistic markup and attributes.</p>");
        }
        html.push_str("</main></body></html>");
        let plain_bytes = html.into_bytes();

        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&plain_bytes).expect("invariant: gzip write");
        let gzip_utf8 = Bytes::from(gz.finish().expect("invariant: gzip finish"));

        let zstd_utf8 = Bytes::from(
            zstd::stream::encode_all(plain_bytes.as_slice(), 3).expect("invariant: zstd encode"),
        );

        // Windows-1252 encoded HTML with accented characters (é = 0xE9, € = 0x80).
        let mut win1252_text = String::from(
            "<!DOCTYPE html><html><head><title>Prix</title></head><body><h1>Café 12€</h1>",
        );
        for _ in 0..64 {
            win1252_text.push_str("<p>Crème brûlée à 9€.</p>");
        }
        win1252_text.push_str("</body></html>");
        let (win1252, _, _) = encoding_rs::WINDOWS_1252.encode(&win1252_text);

        Self {
            plain_utf8: Bytes::from(plain_bytes),
            gzip_utf8,
            zstd_utf8,
            win1252_html: Bytes::from(win1252.into_owned()),
        }
    }
}

async fn start_loopback_server(specimens: Arc<Specimens>) -> (SocketAddr, oneshot::Sender<()>) {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .expect("invariant: loopback listener binds");
    let addr = listener.local_addr().expect("invariant: local addr");
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let spec = Arc::clone(&specimens);
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |req: Request<Incoming>| {
                            let spec = Arc::clone(&spec);
                            async move {
                                let (body, ct, ce) = match req.uri().path() {
                                    "/plain" => (
                                        spec.plain_utf8.clone(),
                                        "text/html; charset=utf-8",
                                        None,
                                    ),
                                    "/gzip" => (
                                        spec.gzip_utf8.clone(),
                                        "text/html; charset=utf-8",
                                        Some("gzip"),
                                    ),
                                    "/zstd" => (
                                        spec.zstd_utf8.clone(),
                                        "text/html; charset=utf-8",
                                        Some("zstd"),
                                    ),
                                    "/win1252" => (
                                        spec.win1252_html.clone(),
                                        "text/html; charset=windows-1252",
                                        None,
                                    ),
                                    _ => (Bytes::from_static(b"not found"), "text/plain", None),
                                };
                                let mut res = Response::builder()
                                    .status(StatusCode::OK)
                                    .header(header::CONTENT_TYPE, HeaderValue::from_static(ct));
                                if let Some(encoding) = ce {
                                    res = res.header(
                                        header::CONTENT_ENCODING,
                                        HeaderValue::from_static(encoding),
                                    );
                                }
                                Ok::<_, Infallible>(
                                    res.body(Full::new(body)).expect("invariant: response builds"),
                                )
                            }
                        });
                        let _ = http1::Builder::new()
                            .keep_alive(true)
                            .serve_connection(io, svc)
                            .await;
                    });
                }
            }
        }
    });

    (addr, stop_tx)
}

async fn bench_case(
    transport: &dyn Transport,
    url: &Url,
    bounds: &FetchBounds,
    clock: &Clock,
    requests: usize,
    expected_bytes: usize,
    verify_win1252: bool,
) -> Value {
    let hop = Hop::get(url.clone());
    // Warm up connection pool once.
    let warm = fetch(transport, &hop, bounds, clock)
        .await
        .expect("invariant: warmup fetch succeeds");
    assert_eq!(warm.status, 200);
    assert_eq!(warm.body.len(), expected_bytes);

    let started = Instant::now();
    let mut total_bytes = 0_usize;
    for _ in 0..requests {
        let fetched = fetch(transport, &hop, bounds, clock)
            .await
            .expect("invariant: fetch-tier request succeeds");
        assert_eq!(fetched.status, 200);
        assert_eq!(fetched.body.len(), expected_bytes);
        if verify_win1252 {
            let ct = fetched
                .headers
                .get("content-type")
                .map_or_else(|| sniff(&fetched.body, url.path()), |v| v);
            let (_, charset) = goodfetch_encoding::content_type(ct);
            let enc = charset
                .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
                .expect("invariant: windows-1252 label resolves");
            let (decoded, _, _) = enc.decode(&fetched.body);
            assert!(
                decoded.contains("Café 12€"),
                "ADR 0119 decoding must preserve windows-1252 Café 12€"
            );
        }
        total_bytes += fetched.body.len();
    }
    let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
    json!({
        "requests": requests,
        "decoded_bytes": total_bytes,
        "ms": elapsed_ms,
    })
}

fn main() {
    let smoke = std::env::args().skip(1).any(|arg| arg == "--smoke");
    let requests = if smoke { 64 } else { 256 };

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("invariant: tokio runtime");

    let report = rt.block_on(async move {
        let specimens = Arc::new(Specimens::build());
        let plain_len = specimens.plain_utf8.len();
        let win1252_len = specimens.win1252_html.len();
        let (addr, stop_tx) = start_loopback_server(Arc::clone(&specimens)).await;

        let config = TransportConfig {
            trust: Trust::default_roots(),
            exceptions: CertificateExceptions::default(),
            client_certificates: None,
            proxy: None,
            egress: Policy::new(&["*"], &[] as &[&str])
                .expect("invariant: policy")
                .with_private_ranges(&[BENCH_HOST])
                .expect("invariant: private range"),
            resolve: HostMapping::new(vec![(
                BENCH_HOST.to_owned(),
                vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            )]),
            clock: Clock::system(),
            resolver: ResolverSource::system(),
            local: None,
            delays: Delays::default(),
        };
        let transport = HyperTransport::new(config).expect("invariant: HyperTransport builds");
        let bounds = FetchBounds {
            first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
            navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
            limits: Limits::default(),
        };
        let clock = Clock::system();
        let port = addr.port();

        let plain = bench_case(
            &transport,
            &Url::parse(&format!("http://{BENCH_HOST}:{port}/plain")).expect("invariant: url"),
            &bounds,
            &clock,
            requests,
            plain_len,
            false,
        )
        .await;
        let gzip = bench_case(
            &transport,
            &Url::parse(&format!("http://{BENCH_HOST}:{port}/gzip")).expect("invariant: url"),
            &bounds,
            &clock,
            requests,
            plain_len,
            false,
        )
        .await;
        let zstd = bench_case(
            &transport,
            &Url::parse(&format!("http://{BENCH_HOST}:{port}/zstd")).expect("invariant: url"),
            &bounds,
            &clock,
            requests,
            plain_len,
            false,
        )
        .await;
        let win1252 = bench_case(
            &transport,
            &Url::parse(&format!("http://{BENCH_HOST}:{port}/win1252")).expect("invariant: url"),
            &bounds,
            &clock,
            requests,
            win1252_len,
            true,
        )
        .await;

        let _ = stop_tx.send(());
        json!({
            "suite": "goodfetch-fetch-tier-bricks",
            "requests_per_case": requests,
            "plain_utf8": plain,
            "gzip_utf8": gzip,
            "zstd_utf8": zstd,
            "windows_1252_decode": win1252,
        })
    });

    println!("{report}");
}
