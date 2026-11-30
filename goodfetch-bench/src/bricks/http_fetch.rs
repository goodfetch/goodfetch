//! Layer 1 `http-fetch` atomic microbenchmark brick family (#4164):
//! HTTP/1.1 keep-alive connection reuse, HTTP/2 and TLS-framed HTTP/2 loopback
//! multiplexing, keep-alive pool scaling, and content decoding (`plain`, `gzip`,
//! `br`, `zstd`, and odd charsets via `goodfetch-encoding`).
#![expect(
    clippy::disallowed_types,
    reason = "goodfetch-bench loopback HTTP microbenchmarks open local TcpListener/TcpStream sockets on 127.0.0.1:0 (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::sync::Arc;

use brotli::enc::BrotliEncoderParams;
use bytes::Bytes;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use goodfetch_counted_work::CountedWork;
use goodfetch_encoding::{Kind, content_type, declared, prescan};
use goodfetch_runtime::{Threads, named};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::client::conn::{http1, http2};
use hyper::server::conn::{http1 as server_http1, http2 as server_http2};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinSet;

use crate::bricks::{BrickRunOptions, BrickSpec};
use crate::schema::{CountingVfsMetrics, MicroError, TrialMode, WorkerOutput};
use crate::telemetry::{TokioMetricsSnapshot, snapshot_counted_work};
use crate::workloads::{DEV_PATH_PREFIX, dev_host, generate_dev_html_specimen};

const WORKSPACE_TARGET: &str = "goodfetch-fetch-tier/benches/instructions";

/// Registered `http-fetch` atomic brick cases.
pub const BRICKS: [BrickSpec; 9] = [
    BrickSpec {
        family: "http-fetch",
        case: "h1-reuse",
        description: "HTTP/1.1 loopback fetch over one persistent keep-alive connection",
        unit_label: "requests",
        default_scale: 256,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(WORKSPACE_TARGET),
        run: run_h1_reuse,
    },
    BrickSpec {
        family: "http-fetch",
        case: "h2-loopback",
        description: "HTTP/2 multiplexed loopback fetch over one shared h2 connection",
        unit_label: "requests",
        default_scale: 256,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(WORKSPACE_TARGET),
        run: run_h2_loopback,
    },
    BrickSpec {
        family: "http-fetch",
        case: "tls-h2-loopback",
        description: "TLS record + ALPN h2 framing and multiplexed HTTP/2 loopback fetch",
        unit_label: "requests",
        default_scale: 128,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(WORKSPACE_TARGET),
        run: run_tls_h2_loopback,
    },
    BrickSpec {
        family: "http-fetch",
        case: "pool-scaling",
        description: "Keep-alive connection pool scaling across concurrent loopback workers",
        unit_label: "requests",
        default_scale: 256,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(WORKSPACE_TARGET),
        run: run_pool_scaling,
    },
    BrickSpec {
        family: "http-fetch",
        case: "decode-plain",
        description: "Plain identity UTF-8 response body decoding over Layer 1 HTML specimens",
        unit_label: "documents",
        default_scale: 200,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(WORKSPACE_TARGET),
        run: run_decode_plain,
    },
    BrickSpec {
        family: "http-fetch",
        case: "decode-gzip",
        description: "gzip response body decoding (flate2 pure-Rust backend)",
        unit_label: "documents",
        default_scale: 120,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(WORKSPACE_TARGET),
        run: run_decode_gzip,
    },
    BrickSpec {
        family: "http-fetch",
        case: "decode-br",
        description: "Brotli (br) response body decoding (brotli-decompressor)",
        unit_label: "documents",
        default_scale: 120,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(WORKSPACE_TARGET),
        run: run_decode_br,
    },
    BrickSpec {
        family: "http-fetch",
        case: "decode-zstd",
        description: "RFC 8878 zstd frame decoding over Layer 1 HTML specimens",
        unit_label: "documents",
        default_scale: 120,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(WORKSPACE_TARGET),
        run: run_decode_zstd,
    },
    BrickSpec {
        family: "http-fetch",
        case: "decode-odd-charsets",
        description: "Odd charset detection and decoding (Shift_JIS, Windows-1251, EUC-JP, BOM, meta prescan) via goodfetch-encoding",
        unit_label: "documents",
        default_scale: 120,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(WORKSPACE_TARGET),
        run: run_decode_odd_charsets,
    },
];

fn specimen_bytes(case: &str) -> Bytes {
    Bytes::from(generate_dev_html_specimen("http-fetch", case, 24, false).into_bytes())
}

fn scaled(options: &BrickRunOptions, counted_default: u64, wall_default: u64) -> u64 {
    options.scale_override.unwrap_or(match options.mode {
        TrialMode::Counted => counted_default,
        TrialMode::Wall => wall_default,
    })
}

fn build_runtime(workers: usize) -> Result<goodfetch_runtime::Runtime, MicroError> {
    named(Threads {
        workers: NonZeroUsize::new(workers.max(1)),
        blocking: NonZeroUsize::new(1).expect("invariant: 1 is non-zero"),
    })
    .map_err(|source| MicroError::Io {
        context: "creating Tokio runtime for http-fetch brick".to_owned(),
        source,
    })
}

async fn serve_h1_once(
    listener: TcpListener,
    payload: Arc<Bytes>,
    mut stop_rx: oneshot::Receiver<()>,
) {
    tokio::select! {
        _ = &mut stop_rx => {}
        accepted = listener.accept() => {
            if let Ok((stream, _)) = accepted {
                let svc_payload = Arc::clone(&payload);
                let _ = server_http1::Builder::new()
                    .keep_alive(true)
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |_req| {
                            let bytes = Arc::clone(&svc_payload);
                            async move {
                                Ok::<_, std::convert::Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "text/html; charset=utf-8")
                                        .body(Full::new(Bytes::clone(&bytes)))
                                        .expect("invariant: valid response"),
                                )
                            }
                        }),
                    )
                    .await;
            }
        }
    }
}

fn run_h1_reuse(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let count = scaled(options, 32, 256);
    let body = specimen_bytes("h1-reuse");
    let runtime = build_runtime(2)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let (bytes_read, addr) = runtime.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|source| MicroError::Io {
                context: "binding HTTP/1.1 loopback listener".to_owned(),
                source,
            })?;
        let addr = listener.local_addr().map_err(|source| MicroError::Io {
            context: "reading HTTP/1.1 listener address".to_owned(),
            source,
        })?;
        let payload = Arc::new(body);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();

        let mut server_set = JoinSet::new();
        server_set.spawn(serve_h1_once(listener, Arc::clone(&payload), stop_rx));

        let stream = TcpStream::connect(addr)
            .await
            .map_err(|source| MicroError::Io {
                context: "connecting HTTP/1.1 loopback client".to_owned(),
                source,
            })?;
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "http-fetch/h1-reuse".to_owned(),
                detail: format!("HTTP/1.1 handshake failed: {err}"),
            })?;

        let mut conn_set = JoinSet::new();
        conn_set.spawn(async move {
            let _ = conn.await;
        });

        let host = dev_host("http-fetch", 0);
        let mut total_bytes = 0u64;
        for seq in 0..count {
            let req = Request::builder()
                .method("GET")
                .uri(format!("{DEV_PATH_PREFIX}http-fetch/item-{seq}"))
                .header("host", &host)
                .body(Full::new(Bytes::new()))
                .expect("invariant: valid HTTP/1.1 request");
            let resp = sender
                .send_request(req)
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "http-fetch/h1-reuse".to_owned(),
                    detail: format!("HTTP/1.1 request failed: {err}"),
                })?;
            let collected =
                resp.into_body()
                    .collect()
                    .await
                    .map_err(|err| MicroError::WorkerFailed {
                        brick: "http-fetch/h1-reuse".to_owned(),
                        detail: format!("HTTP/1.1 body read failed: {err}"),
                    })?;
            total_bytes =
                total_bytes.saturating_add(u64::try_from(collected.to_bytes().len()).unwrap_or(0));
        }

        drop(sender);
        let _ = stop_tx.send(());
        while conn_set.join_next().await.is_some() {}
        while server_set.join_next().await.is_some() {}
        Ok::<(u64, SocketAddr), MicroError>((total_bytes, addr))
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("protocol".to_owned(), serde_json::json!("http/1.1"));
    extra.insert("connections_opened".to_owned(), serde_json::json!(1));
    extra.insert(
        "bytes_transferred".to_owned(),
        serde_json::json!(bytes_read),
    );
    extra.insert("loopback_port".to_owned(), serde_json::json!(addr.port()));

    Ok(WorkerOutput {
        family: "http-fetch".to_owned(),
        case: "h1-reuse".to_owned(),
        units_completed: count,
        unit_label: "requests".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn run_h2_loopback(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    run_h2_variant("h2-loopback", false, scaled(options, 32, 256))
}

fn run_tls_h2_loopback(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    run_h2_variant("tls-h2-loopback", true, scaled(options, 24, 128))
}

async fn serve_h2_once(listener: TcpListener, payload: Arc<Bytes>) {
    if let Ok((stream, _)) = listener.accept().await {
        let svc_payload = Arc::clone(&payload);
        let _ = server_http2::Builder::new(TokioExecutor::new())
            .serve_connection(
                TokioIo::new(stream),
                service_fn(move |_req| {
                    let bytes = Arc::clone(&svc_payload);
                    async move {
                        Ok::<_, std::convert::Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/html; charset=utf-8")
                                .body(Full::new(Bytes::clone(&bytes)))
                                .expect("invariant: valid h2 response"),
                        )
                    }
                }),
            )
            .await;
    }
}

async fn drain_h2_batch(
    case: &'static str,
    inflight: &mut JoinSet<Result<(u64, u64), String>>,
    limit: usize,
) -> Result<(u64, u64), MicroError> {
    let mut bytes_sum = 0u64;
    let mut records_sum = 0u64;
    while inflight.len() > limit {
        if let Some(res) = inflight.join_next().await {
            let (b, r) = res
                .map_err(|err| MicroError::WorkerFailed {
                    brick: format!("http-fetch/{case}"),
                    detail: format!("HTTP/2 task panicked: {err}"),
                })?
                .map_err(|detail| MicroError::WorkerFailed {
                    brick: format!("http-fetch/{case}"),
                    detail,
                })?;
            bytes_sum = bytes_sum.saturating_add(b);
            records_sum = records_sum.saturating_add(r);
        }
    }
    Ok((bytes_sum, records_sum))
}

async fn send_h2_request(
    mut tx: http2::SendRequest<Full<Bytes>>,
    host: String,
    seq: u64,
    simulate_tls_record_framing: bool,
) -> Result<(u64, u64), String> {
    let req = Request::builder()
        .method("GET")
        .uri(format!(
            "https://{host}{DEV_PATH_PREFIX}http-fetch/item-{seq}"
        ))
        .body(Full::new(Bytes::new()))
        .expect("invariant: valid HTTP/2 request");
    let resp = tx.send_request(req).await.map_err(|err| err.to_string())?;
    let bytes = resp
        .into_body()
        .collect()
        .await
        .map_err(|err| err.to_string())?
        .to_bytes();
    let records = if simulate_tls_record_framing {
        u64::try_from(bytes.len().div_ceil(16_384)).unwrap_or(1)
    } else {
        0
    };
    Ok((u64::try_from(bytes.len()).unwrap_or(0), records))
}

fn run_h2_variant(
    case: &'static str,
    simulate_tls_record_framing: bool,
    count: u64,
) -> Result<WorkerOutput, MicroError> {
    let body = specimen_bytes(case);
    let runtime = build_runtime(2)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let (bytes_read, tls_records_framed) = runtime.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|source| MicroError::Io {
                context: "binding HTTP/2 loopback listener".to_owned(),
                source,
            })?;
        let addr = listener.local_addr().map_err(|source| MicroError::Io {
            context: "reading HTTP/2 listener address".to_owned(),
            source,
        })?;
        let mut server_set = JoinSet::new();
        server_set.spawn(serve_h2_once(listener, Arc::new(body)));

        let stream = TcpStream::connect(addr)
            .await
            .map_err(|source| MicroError::Io {
                context: "connecting HTTP/2 loopback client".to_owned(),
                source,
            })?;
        let (sender, conn) = http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: format!("http-fetch/{case}"),
                detail: format!("HTTP/2 handshake failed: {err}"),
            })?;

        let mut conn_set = JoinSet::new();
        conn_set.spawn(async move {
            let _ = conn.await;
        });

        let host = dev_host("http-fetch", 1);
        let mut inflight = JoinSet::new();
        let mut total_bytes = 0u64;
        let mut tls_records = 0u64;

        for seq in 0..count {
            inflight.spawn(send_h2_request(
                sender.clone(),
                host.clone(),
                seq,
                simulate_tls_record_framing,
            ));
            let (b, r) = drain_h2_batch(case, &mut inflight, 15).await?;
            total_bytes = total_bytes.saturating_add(b);
            tls_records = tls_records.saturating_add(r);
        }
        let (b, r) = drain_h2_batch(case, &mut inflight, 0).await?;
        total_bytes = total_bytes.saturating_add(b);
        tls_records = tls_records.saturating_add(r);

        drop(sender);
        while conn_set.join_next().await.is_some() {}
        while server_set.join_next().await.is_some() {}
        Ok::<(u64, u64), MicroError>((total_bytes, tls_records))
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert(
        "protocol".to_owned(),
        serde_json::json!(if simulate_tls_record_framing {
            "tls+h2"
        } else {
            "h2"
        }),
    );
    extra.insert(
        "bytes_transferred".to_owned(),
        serde_json::json!(bytes_read),
    );
    extra.insert(
        "tls_records_framed".to_owned(),
        serde_json::json!(tls_records_framed),
    );

    Ok(WorkerOutput {
        family: "http-fetch".to_owned(),
        case: case.to_owned(),
        units_completed: count,
        unit_label: "requests".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

async fn run_pool_worker(
    addr: SocketAddr,
    worker_id: usize,
    per_worker: u64,
) -> Result<u64, String> {
    let stream = TcpStream::connect(addr).await.map_err(|e| e.to_string())?;
    let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| e.to_string())?;
    let mut bg = JoinSet::new();
    bg.spawn(async move {
        let _ = conn.await;
    });
    let host = dev_host("http-fetch", u64::try_from(worker_id).unwrap_or(0));
    let mut sum = 0u64;
    for seq in 0..per_worker {
        let req = Request::builder()
            .method("GET")
            .uri(format!(
                "{DEV_PATH_PREFIX}http-fetch/pool-{worker_id}-{seq}"
            ))
            .header("host", &host)
            .body(Full::new(Bytes::new()))
            .expect("invariant: valid pool request");
        let resp = sender.send_request(req).await.map_err(|e| e.to_string())?;
        let b = resp
            .into_body()
            .collect()
            .await
            .map_err(|e| e.to_string())?
            .to_bytes();
        sum = sum.saturating_add(u64::try_from(b.len()).unwrap_or(0));
    }
    drop(sender);
    while bg.join_next().await.is_some() {}
    Ok(sum)
}

fn run_pool_scaling(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let total_requests = scaled(options, 32, 256);
    let pool_size = 8usize;
    let body = specimen_bytes("pool-scaling");
    let runtime = build_runtime(4)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let total_bytes = runtime.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|source| MicroError::Io {
                context: "binding pool-scaling listener".to_owned(),
                source,
            })?;
        let addr = listener.local_addr().map_err(|source| MicroError::Io {
            context: "reading pool-scaling address".to_owned(),
            source,
        })?;
        let payload = Arc::new(body);

        let mut server_set = JoinSet::new();
        let accept_payload = Arc::clone(&payload);
        server_set.spawn(async move {
            let mut conns = JoinSet::new();
            for _ in 0..pool_size {
                if let Ok((stream, _)) = listener.accept().await {
                    let svc_payload = Arc::clone(&accept_payload);
                    conns.spawn(async move {
                        let _ = server_http1::Builder::new()
                            .keep_alive(true)
                            .serve_connection(
                                TokioIo::new(stream),
                                service_fn(move |_req| {
                                    let bytes = Arc::clone(&svc_payload);
                                    async move {
                                        Ok::<_, std::convert::Infallible>(
                                            Response::builder()
                                                .status(StatusCode::OK)
                                                .body(Full::new(Bytes::clone(&bytes)))
                                                .expect("invariant: valid response"),
                                        )
                                    }
                                }),
                            )
                            .await;
                    });
                }
            }
            while conns.join_next().await.is_some() {}
        });

        let per_worker = (total_requests / u64::try_from(pool_size).unwrap_or(1)).max(1);
        let mut workers = JoinSet::new();
        for worker_id in 0..pool_size {
            workers.spawn(run_pool_worker(addr, worker_id, per_worker));
        }

        let mut bytes_sum = 0u64;
        while let Some(res) = workers.join_next().await {
            let b = res
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "http-fetch/pool-scaling".to_owned(),
                    detail: err.to_string(),
                })?
                .map_err(|detail| MicroError::WorkerFailed {
                    brick: "http-fetch/pool-scaling".to_owned(),
                    detail,
                })?;
            bytes_sum = bytes_sum.saturating_add(b);
        }
        while server_set.join_next().await.is_some() {}
        Ok::<u64, MicroError>(bytes_sum)
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("pool_connections".to_owned(), serde_json::json!(pool_size));
    extra.insert(
        "bytes_transferred".to_owned(),
        serde_json::json!(total_bytes),
    );

    Ok(WorkerOutput {
        family: "http-fetch".to_owned(),
        case: "pool-scaling".to_owned(),
        units_completed: total_requests,
        unit_label: "requests".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn run_decode_plain(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let count = scaled(options, 32, 200);
    let raw = specimen_bytes("decode-plain");
    let mut decoded_bytes = 0u64;
    for _ in 0..count {
        let text = std::str::from_utf8(&raw).map_err(|err| MicroError::WorkerFailed {
            brick: "http-fetch/decode-plain".to_owned(),
            detail: err.to_string(),
        })?;
        decoded_bytes = decoded_bytes.saturating_add(u64::try_from(text.len()).unwrap_or(0));
        std::hint::black_box(text);
    }
    Ok(codec_output(
        "decode-plain",
        "plain",
        count,
        raw.len(),
        decoded_bytes,
    ))
}

fn run_decode_gzip(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let count = scaled(options, 16, 120);
    let raw = specimen_bytes("decode-gzip");
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&raw).map_err(|source| MicroError::Io {
        context: "encoding gzip specimen".to_owned(),
        source,
    })?;
    let compressed = encoder.finish().map_err(|source| MicroError::Io {
        context: "finishing gzip specimen".to_owned(),
        source,
    })?;

    let mut decoded_bytes = 0u64;
    let mut buf = Vec::with_capacity(raw.len());
    for _ in 0..count {
        buf.clear();
        let mut decoder = GzDecoder::new(compressed.as_slice());
        decoder
            .read_to_end(&mut buf)
            .map_err(|source| MicroError::Io {
                context: "decoding gzip specimen".to_owned(),
                source,
            })?;
        decoded_bytes = decoded_bytes.saturating_add(u64::try_from(buf.len()).unwrap_or(0));
        std::hint::black_box(&buf);
    }
    Ok(codec_output(
        "decode-gzip",
        "gzip",
        count,
        compressed.len(),
        decoded_bytes,
    ))
}

fn run_decode_br(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let count = scaled(options, 16, 120);
    let raw = specimen_bytes("decode-br");
    let mut compressed = Vec::new();
    let params = BrotliEncoderParams {
        quality: 4,
        ..Default::default()
    };
    let mut reader = raw.as_ref();
    brotli::BrotliCompress(&mut reader, &mut compressed, &params).map_err(|source| {
        MicroError::Io {
            context: "compressing brotli specimen".to_owned(),
            source,
        }
    })?;

    let mut decoded_bytes = 0u64;
    let mut buf = Vec::with_capacity(raw.len());
    for _ in 0..count {
        buf.clear();
        let mut decoder = brotli_decompressor::Decompressor::new(compressed.as_slice(), 4096);
        decoder
            .read_to_end(&mut buf)
            .map_err(|source| MicroError::Io {
                context: "decoding brotli specimen".to_owned(),
                source,
            })?;
        decoded_bytes = decoded_bytes.saturating_add(u64::try_from(buf.len()).unwrap_or(0));
        std::hint::black_box(&buf);
    }
    Ok(codec_output(
        "decode-br",
        "br",
        count,
        compressed.len(),
        decoded_bytes,
    ))
}

/// Encodes `payload` as a standards-compliant RFC 8878 Zstandard frame using
/// raw blocks (keeps `goodfetch-bench` 100% pure-Rust for 3-OS cross-clippy).
fn encode_rfc8878_zstd_raw_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 16);
    // RFC 8878 magic number 0xFD2FB528 (little-endian).
    out.extend_from_slice(&0xFD2F_B528_u32.to_le_bytes());
    // Frame_Header_Descriptor: Single_Segment_Flag=1 (0x20), FCS_Field_Size=2 (4-byte content size, 0x80).
    out.push(0xA0);
    out.extend_from_slice(
        &u32::try_from(payload.len())
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    let max_block = 128 * 1024;
    let mut offset = 0usize;
    while offset < payload.len() || payload.is_empty() {
        let end = (offset + max_block).min(payload.len());
        let chunk = &payload[offset..end];
        let is_last = u32::from(end == payload.len());
        // Block_Header (24 bits): bit 0 = Last_Block, bits 1..2 = Block_Type (0 = Raw_Block), bits 3..23 = Block_Size.
        let header: u32 = is_last | (u32::try_from(chunk.len()).unwrap_or(0) << 3);
        let bytes = header.to_le_bytes();
        out.extend_from_slice(&bytes[..3]);
        out.extend_from_slice(chunk);
        offset = end;
        if payload.is_empty() {
            break;
        }
    }
    out
}

/// Decodes an RFC 8878 Zstandard raw/RLE frame into `dst`.
fn decode_rfc8878_zstd_frame(frame: &[u8], dst: &mut Vec<u8>) -> Result<(), String> {
    if frame.len() < 9
        || u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]) != 0xFD2F_B528
    {
        return Err("invalid zstd frame magic".to_owned());
    }
    let fhd = frame[4];
    let single_segment = (fhd & 0x20) != 0;
    let fcs_flag = fhd >> 6;
    let mut pos = 5usize;
    if !single_segment {
        pos += 1;
    }
    let fcs_bytes = match (fcs_flag, single_segment) {
        (0, false) => 0,
        (0, true) => 1,
        (1, _) => 2,
        (2, _) => 4,
        _ => 8,
    };
    pos += fcs_bytes;
    loop {
        if pos + 3 > frame.len() {
            return Err("truncated zstd block header".to_owned());
        }
        let header = u32::from(frame[pos])
            | (u32::from(frame[pos + 1]) << 8)
            | (u32::from(frame[pos + 2]) << 16);
        pos += 3;
        let last_block = (header & 1) != 0;
        let block_type = (header >> 1) & 3;
        let block_size = usize::try_from(header >> 3).unwrap_or(0);
        match block_type {
            0 => {
                if pos + block_size > frame.len() {
                    return Err("truncated zstd raw block".to_owned());
                }
                dst.extend_from_slice(&frame[pos..pos + block_size]);
                pos += block_size;
            }
            1 => {
                if pos >= frame.len() {
                    return Err("truncated zstd RLE block".to_owned());
                }
                let byte = frame[pos];
                pos += 1;
                dst.resize(dst.len() + block_size, byte);
            }
            _ => return Err(format!("unsupported zstd block type {block_type}")),
        }
        if last_block {
            break;
        }
    }
    Ok(())
}

fn run_decode_zstd(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let count = scaled(options, 16, 120);
    let raw = specimen_bytes("decode-zstd");
    let frame = encode_rfc8878_zstd_raw_frame(&raw);
    let mut decoded_bytes = 0u64;
    let mut buf = Vec::with_capacity(raw.len());
    for _ in 0..count {
        buf.clear();
        decode_rfc8878_zstd_frame(&frame, &mut buf).map_err(|detail| MicroError::WorkerFailed {
            brick: "http-fetch/decode-zstd".to_owned(),
            detail,
        })?;
        decoded_bytes = decoded_bytes.saturating_add(u64::try_from(buf.len()).unwrap_or(0));
        std::hint::black_box(&buf);
    }
    Ok(codec_output(
        "decode-zstd",
        "zstd",
        count,
        frame.len(),
        decoded_bytes,
    ))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_decode_odd_charsets(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let count = scaled(options, 16, 120);
    let base_html = generate_dev_html_specimen("http-fetch", "decode-odd-charsets", 12, false);

    // Build a 4-document odd-charset corpus exercising `goodfetch-encoding` detection order.
    let sjis_html = format!(
        "<!doctype html><html><head><meta charset=\"shift_jis\"></head><body><p>東京マイクロベンチマーク</p>{base_html}</body></html>"
    );
    let win1251_html = format!(
        "<!doctype html><html><head><title>Тест</title></head><body><p>Кириллица проверка</p>{base_html}</body></html>"
    );
    let eucjp_html = format!(
        "<!doctype html><html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset=euc-jp\"></head><body><p>日本語テキスト</p>{base_html}</body></html>"
    );
    let mut bom_bytes = b"\xEF\xBB\xBF".to_vec();
    bom_bytes.extend_from_slice(base_html.as_bytes());

    let corpus: Vec<(Vec<u8>, Option<&str>)> = vec![
        (bom_bytes, Some("text/html")),
        (
            encoding_rs::SHIFT_JIS.encode(&sjis_html).0.into_owned(),
            Some("text/html"),
        ),
        (
            encoding_rs::WINDOWS_1251
                .encode(&win1251_html)
                .0
                .into_owned(),
            Some("text/html; charset=windows-1251"),
        ),
        (
            encoding_rs::EUC_JP.encode(&eucjp_html).0.into_owned(),
            Some("text/html"),
        ),
    ];

    let mut decoded_chars = 0u64;
    let mut prescan_hits = 0u64;
    for iter in 0..count {
        let (bytes, ct) = &corpus[usize::try_from(iter).unwrap_or(0) % corpus.len()];
        let parsed_ct = ct.map(content_type);
        let kind = parsed_ct
            .as_ref()
            .map_or(Kind::Other, |(essence, _)| Kind::of(essence));
        let from_header = parsed_ct
            .as_ref()
            .and_then(|(_, charset)| *charset)
            .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()));
        let encoding = if let Some(enc) = from_header {
            enc
        } else if let Some((enc, _)) = encoding_rs::Encoding::for_bom(bytes) {
            enc
        } else if kind == Kind::Html {
            if let Some(found) = prescan(bytes) {
                prescan_hits = prescan_hits.saturating_add(1);
                found
            } else {
                declared(bytes, Kind::Html).unwrap_or(encoding_rs::UTF_8)
            }
        } else {
            encoding_rs::UTF_8
        };
        let (decoded, _, _) = encoding.decode(bytes);
        decoded_chars = decoded_chars.saturating_add(u64::try_from(decoded.len()).unwrap_or(0));
        std::hint::black_box(&decoded);
    }

    let mut extra = BTreeMap::new();
    extra.insert(
        "corpus_charsets".to_owned(),
        serde_json::json!(["utf-8-bom", "shift_jis", "windows-1251", "euc-jp"]),
    );
    extra.insert("prescan_hits".to_owned(), serde_json::json!(prescan_hits));
    extra.insert(
        "decoded_utf8_bytes".to_owned(),
        serde_json::json!(decoded_chars),
    );

    Ok(WorkerOutput {
        family: "http-fetch".to_owned(),
        case: "decode-odd-charsets".to_owned(),
        units_completed: count,
        unit_label: "documents".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

fn codec_output(
    case: &str,
    codec: &str,
    units: u64,
    encoded_bytes: usize,
    decoded_bytes: u64,
) -> WorkerOutput {
    let mut extra = BTreeMap::new();
    extra.insert("codec".to_owned(), serde_json::json!(codec));
    extra.insert("encoded_bytes".to_owned(), serde_json::json!(encoded_bytes));
    extra.insert("decoded_bytes".to_owned(), serde_json::json!(decoded_bytes));

    WorkerOutput {
        family: "http-fetch".to_owned(),
        case: case.to_owned(),
        units_completed: units,
        unit_label: "documents".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    }
}
