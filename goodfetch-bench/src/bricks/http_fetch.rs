//! Layer 1 `http-fetch` atomic microbenchmark brick family (#4164):
//! HTTP/1.1 keep-alive connection reuse, HTTP/2 and real TLS 1.3 + ALPN `h2`
//! loopback multiplexing, keep-alive pool scaling, and content decoding
//! (`plain`, `gzip`, `br`, real `zstd`, and ADR 0119 odd charsets via
//! `goodfetch-encoding` + `goodfetch-fetch-tier`).
//!
//! Size: one concern, the Layer 1 `http-fetch` brick family kept together so
//! its loopback HTTP/1.1, HTTP/2, TLS 1.3 + ALPN `h2`, and content/charset
//! decoding bricks share one specimen generator and server harness.
#![expect(
    clippy::disallowed_types,
    reason = "goodfetch-bench loopback HTTP microbenchmarks open local TcpListener/TcpStream sockets on 127.0.0.1:0 (ADR 0060)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench loopback HTTP servers spawn connection tasks on a per-brick Tokio runtime and abort/await them before exit (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::SocketAddr;
use std::sync::Arc;

use brotli::enc::BrotliEncoderParams;
use bytes::Bytes;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use goodfetch_counted_work::CountedWork;
use goodfetch_encoding::{Kind, content_type, declared};
use goodfetch_fetch_tier::sniff;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::client::conn::{http1, http2};
use hyper::server::conn::{http1 as server_http1, http2 as server_http2};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::bricks::{BrickRunOptions, BrickSpec, build_runtime};
use crate::schema::{CountingVfsMetrics, MicroError, WorkerOutput};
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
        description: "Real rustls TLS 1.3 + ALPN h2 handshake and multiplexed HTTP/2 loopback fetch",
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
        description: "Plain identity UTF-8 response body decoding and MIME sniffing via goodfetch-fetch-tier",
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
        description: "Real compressed Zstandard (zstd) response body decoding",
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
        description: "ADR 0119 charset detection (BOM first, Content-Type, meta prescan, UTF-8) via goodfetch-encoding and goodfetch-fetch-tier",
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

async fn spawn_http1_server(
    body: Bytes,
) -> Result<(SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>), MicroError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|source| MicroError::Io {
            context: "binding loopback HTTP/1.1 listener".to_owned(),
            source,
        })?;
    let addr = listener.local_addr().map_err(|source| MicroError::Io {
        context: "reading loopback HTTP/1.1 listener addr".to_owned(),
        source,
    })?;
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let mut conns = JoinSet::new();
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break; };
                    let _ = stream.set_nodelay(true);
                    let payload = body.clone();
                    conns.spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |_req: Request<hyper::body::Incoming>| {
                            let body = payload.clone();
                            async move {
                                Ok::<_, std::convert::Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "text/html; charset=utf-8")
                                        .body(Full::new(body))
                                        .expect("invariant: valid HTTP/1.1 response"),
                                )
                            }
                        });
                        let _ = server_http1::Builder::new()
                            .keep_alive(true)
                            .serve_connection(io, svc)
                            .await;
                    });
                }
            }
        }
        conns.abort_all();
    });
    Ok((addr, stop_tx, handle))
}

async fn spawn_http2_server(
    body: Bytes,
) -> Result<(SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>), MicroError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|source| MicroError::Io {
            context: "binding loopback HTTP/2 listener".to_owned(),
            source,
        })?;
    let addr = listener.local_addr().map_err(|source| MicroError::Io {
        context: "reading loopback HTTP/2 listener addr".to_owned(),
        source,
    })?;
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let mut conns = JoinSet::new();
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break; };
                    let _ = stream.set_nodelay(true);
                    let payload = body.clone();
                    conns.spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |_req: Request<hyper::body::Incoming>| {
                            let body = payload.clone();
                            async move {
                                Ok::<_, std::convert::Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "text/html; charset=utf-8")
                                        .body(Full::new(body))
                                        .expect("invariant: valid HTTP/2 response"),
                                )
                            }
                        });
                        let _ = server_http2::Builder::new(TokioExecutor::new())
                            .serve_connection(io, svc)
                            .await;
                    });
                }
            }
        }
        conns.abort_all();
    });
    Ok((addr, stop_tx, handle))
}

fn build_loopback_tls_configs() -> Result<(TlsAcceptor, TlsConnector), MicroError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let certified =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
            .map_err(|err| MicroError::WorkerFailed {
                brick: "http-fetch/tls-h2-loopback".to_owned(),
                detail: format!("rcgen failed to generate loopback certificate: {err}"),
            })?;
    let cert_der: CertificateDer<'static> = certified.cert.der().clone();
    let key_der = PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into());

    let mut server_cfg = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|err| MicroError::WorkerFailed {
            brick: "http-fetch/tls-h2-loopback".to_owned(),
            detail: format!("rustls server protocol config failed: {err}"),
        })?
        .with_no_client_auth()
        .with_single_cert(vec![cert_der.clone()], key_der)
        .map_err(|err| MicroError::WorkerFailed {
            brick: "http-fetch/tls-h2-loopback".to_owned(),
            detail: format!("rustls server cert config failed: {err}"),
        })?;
    server_cfg.alpn_protocols = vec![b"h2".to_vec()];

    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(cert_der)
        .map_err(|err| MicroError::WorkerFailed {
            brick: "http-fetch/tls-h2-loopback".to_owned(),
            detail: format!("rustls root store add failed: {err}"),
        })?;
    let mut client_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| MicroError::WorkerFailed {
            brick: "http-fetch/tls-h2-loopback".to_owned(),
            detail: format!("rustls client protocol config failed: {err}"),
        })?
        .with_root_certificates(roots)
        .with_no_client_auth();
    client_cfg.alpn_protocols = vec![b"h2".to_vec()];

    Ok((
        TlsAcceptor::from(Arc::new(server_cfg)),
        TlsConnector::from(Arc::new(client_cfg)),
    ))
}

async fn spawn_tls_http2_server(
    body: Bytes,
    acceptor: TlsAcceptor,
) -> Result<(SocketAddr, oneshot::Sender<()>, tokio::task::JoinHandle<()>), MicroError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|source| MicroError::Io {
            context: "binding loopback TLS+HTTP/2 listener".to_owned(),
            source,
        })?;
    let addr = listener.local_addr().map_err(|source| MicroError::Io {
        context: "reading loopback TLS+HTTP/2 listener addr".to_owned(),
        source,
    })?;
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let mut conns = JoinSet::new();
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break; };
                    let _ = stream.set_nodelay(true);
                    let payload = body.clone();
                    let acceptor = acceptor.clone();
                    conns.spawn(async move {
                        let Ok(tls_stream) = acceptor.accept(stream).await else { return; };
                        let io = TokioIo::new(tls_stream);
                        let svc = service_fn(move |_req: Request<hyper::body::Incoming>| {
                            let body = payload.clone();
                            async move {
                                Ok::<_, std::convert::Infallible>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "text/html; charset=utf-8")
                                        .body(Full::new(body))
                                        .expect("invariant: valid TLS HTTP/2 response"),
                                )
                            }
                        });
                        let _ = server_http2::Builder::new(TokioExecutor::new())
                            .serve_connection(io, svc)
                            .await;
                    });
                }
            }
        }
        conns.abort_all();
    });
    Ok((addr, stop_tx, handle))
}

fn run_h1_reuse(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let requests = options.scale(32, 256);
    let body = specimen_bytes("h1-reuse");
    let runtime = build_runtime("http-fetch/h1-reuse", 2, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let total_bytes: u64 = runtime.block_on(async move {
        let (addr, stop_tx, server_handle) = spawn_http1_server(body).await?;
        let stream = TcpStream::connect(addr)
            .await
            .map_err(|source| MicroError::Io {
                context: "connecting loopback HTTP/1.1 client".to_owned(),
                source,
            })?;
        let _ = stream.set_nodelay(true);
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "http-fetch/h1-reuse".to_owned(),
                detail: format!("HTTP/1.1 handshake failed: {err}"),
            })?;
        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });

        let host = dev_host("http-fetch", 0);
        let mut received_bytes = 0u64;
        for idx in 0..requests {
            let req = Request::builder()
                .uri(format!("{DEV_PATH_PREFIX}/http-fetch/h1-reuse/{idx}"))
                .header("host", &host)
                .body(Full::new(Bytes::new()))
                .expect("invariant: valid request");
            let resp = sender
                .send_request(req)
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "http-fetch/h1-reuse".to_owned(),
                    detail: format!("HTTP/1.1 request {idx} failed: {err}"),
                })?;
            let bytes = resp
                .into_body()
                .collect()
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "http-fetch/h1-reuse".to_owned(),
                    detail: format!("reading HTTP/1.1 body {idx} failed: {err}"),
                })?
                .to_bytes();
            received_bytes = received_bytes.saturating_add(bytes.len() as u64);
        }

        drop(sender);
        let _ = stop_tx.send(());
        let _ = conn_task.await;
        let _ = server_handle.await;
        Ok::<u64, MicroError>(received_bytes)
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("protocol".to_owned(), serde_json::json!("http/1.1"));
    extra.insert("connections_opened".to_owned(), serde_json::json!(1));
    extra.insert("received_bytes".to_owned(), serde_json::json!(total_bytes));

    Ok(WorkerOutput {
        family: "http-fetch".to_owned(),
        case: "h1-reuse".to_owned(),
        units_completed: requests,
        unit_label: "requests".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn run_h2_loopback(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let requests = options.scale(32, 256);
    let concurrency: usize = 16;
    let body = specimen_bytes("h2-loopback");
    let runtime = build_runtime("http-fetch/h2-loopback", 2, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let total_bytes: u64 = runtime.block_on(async move {
        let (addr, stop_tx, server_handle) = spawn_http2_server(body).await?;
        let stream = TcpStream::connect(addr)
            .await
            .map_err(|source| MicroError::Io {
                context: "connecting loopback HTTP/2 client".to_owned(),
                source,
            })?;
        let _ = stream.set_nodelay(true);
        let (sender, conn) = http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "http-fetch/h2-loopback".to_owned(),
                detail: format!("HTTP/2 handshake failed: {err}"),
            })?;
        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });

        let received_bytes = drive_h2_streams(
            "http-fetch/h2-loopback",
            "h2-loopback",
            sender,
            requests,
            concurrency,
        )
        .await?;

        let _ = stop_tx.send(());
        let _ = conn_task.await;
        let _ = server_handle.await;
        Ok::<u64, MicroError>(received_bytes)
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("protocol".to_owned(), serde_json::json!("h2c"));
    extra.insert("max_in_flight".to_owned(), serde_json::json!(concurrency));
    extra.insert("received_bytes".to_owned(), serde_json::json!(total_bytes));

    Ok(WorkerOutput {
        family: "http-fetch".to_owned(),
        case: "h2-loopback".to_owned(),
        units_completed: requests,
        unit_label: "requests".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

async fn drive_h2_streams(
    brick_label: &str,
    case: &str,
    sender: http2::SendRequest<Full<Bytes>>,
    requests: u64,
    concurrency: usize,
) -> Result<u64, MicroError> {
    let host = Arc::new(dev_host("http-fetch", 0));
    let mut set = JoinSet::new();
    let mut received_bytes = 0u64;
    let mut dispatched = 0u64;

    while dispatched < requests || !set.is_empty() {
        while dispatched < requests && set.len() < concurrency {
            let idx = dispatched;
            dispatched += 1;
            let mut tx = sender.clone();
            let host = Arc::clone(&host);
            let case_name = case.to_owned();
            set.spawn(async move {
                let req = Request::builder()
                    .uri(format!(
                        "https://{host}{DEV_PATH_PREFIX}/http-fetch/{case_name}/{idx}"
                    ))
                    .body(Full::new(Bytes::new()))
                    .expect("invariant: valid h2 request");
                let resp = tx.send_request(req).await.map_err(|err| err.to_string())?;
                let bytes = resp
                    .into_body()
                    .collect()
                    .await
                    .map_err(|err| err.to_string())?
                    .to_bytes();
                Ok::<u64, String>(bytes.len() as u64)
            });
        }
        if let Some(joined) = set.join_next().await {
            let n = joined
                .map_err(|err| MicroError::WorkerFailed {
                    brick: brick_label.to_owned(),
                    detail: format!("HTTP/2 worker task panicked: {err}"),
                })?
                .map_err(|detail| MicroError::WorkerFailed {
                    brick: brick_label.to_owned(),
                    detail,
                })?;
            received_bytes = received_bytes.saturating_add(n);
        }
    }
    Ok(received_bytes)
}

fn run_tls_h2_loopback(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let requests = options.scale(16, 128);
    let concurrency: usize = 8;
    let body = specimen_bytes("tls-h2-loopback");
    let (acceptor, connector) = build_loopback_tls_configs()?;
    let runtime = build_runtime("http-fetch/tls-h2-loopback", 2, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let (total_bytes, alpn, tls_version) = runtime.block_on(async move {
        let (addr, stop_tx, server_handle) = spawn_tls_http2_server(body, acceptor).await?;
        let tcp = TcpStream::connect(addr)
            .await
            .map_err(|source| MicroError::Io {
                context: "connecting loopback TLS+HTTP/2 client".to_owned(),
                source,
            })?;
        let _ = tcp.set_nodelay(true);
        let server_name =
            ServerName::try_from("localhost").expect("invariant: localhost is a valid ServerName");
        let tls_stream = connector
            .connect(server_name, tcp)
            .await
            .map_err(|source| MicroError::Io {
                context: "performing rustls TLS handshake for tls-h2-loopback".to_owned(),
                source,
            })?;

        let (_, conn_info) = tls_stream.get_ref();
        let negotiated_alpn = conn_info
            .alpn_protocol()
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .unwrap_or_default();
        if negotiated_alpn != "h2" {
            return Err(MicroError::WorkerFailed {
                brick: "http-fetch/tls-h2-loopback".to_owned(),
                detail: format!("expected negotiated ALPN `h2`, got `{negotiated_alpn}`"),
            });
        }
        let negotiated_version = conn_info
            .protocol_version()
            .map_or_else(|| "unknown".to_owned(), |v| format!("{v:?}"));

        let (sender, conn) = http2::handshake(TokioExecutor::new(), TokioIo::new(tls_stream))
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "http-fetch/tls-h2-loopback".to_owned(),
                detail: format!("TLS+HTTP/2 handshake failed: {err}"),
            })?;
        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });

        let received_bytes = drive_h2_streams(
            "http-fetch/tls-h2-loopback",
            "tls-h2-loopback",
            sender,
            requests,
            concurrency,
        )
        .await?;

        let _ = stop_tx.send(());
        let _ = conn_task.await;
        let _ = server_handle.await;
        Ok::<(u64, String, String), MicroError>((
            received_bytes,
            negotiated_alpn,
            negotiated_version,
        ))
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("protocol".to_owned(), serde_json::json!("tls+h2"));
    extra.insert("alpn".to_owned(), serde_json::json!(alpn));
    extra.insert("tls_version".to_owned(), serde_json::json!(tls_version));
    extra.insert("received_bytes".to_owned(), serde_json::json!(total_bytes));

    Ok(WorkerOutput {
        family: "http-fetch".to_owned(),
        case: "tls-h2-loopback".to_owned(),
        units_completed: requests,
        unit_label: "requests".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn run_pool_scaling(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let total_requests = options.scale(32, 256);
    let pool_size: usize = 8.min(usize::try_from(total_requests).unwrap_or(8)).max(1);
    let pool_u64 = u64::try_from(pool_size).unwrap_or(1);
    let base_per_worker = total_requests / pool_u64;
    let remainder = total_requests % pool_u64;
    let body = specimen_bytes("pool-scaling");
    let runtime = build_runtime("http-fetch/pool-scaling", 4, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let (executed_requests, total_bytes) = runtime.block_on(async move {
        let (addr, stop_tx, server_handle) = spawn_http1_server(body).await?;
        let host = Arc::new(dev_host("http-fetch", 0));
        let mut set = JoinSet::new();

        for worker_id in 0..pool_size {
            let worker_requests = base_per_worker
                + u64::from(u64::try_from(worker_id).unwrap_or(u64::MAX) < remainder);
            let host = Arc::clone(&host);
            set.spawn(async move {
                let stream = TcpStream::connect(addr)
                    .await
                    .map_err(|err| err.to_string())?;
                let _ = stream.set_nodelay(true);
                let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
                    .await
                    .map_err(|err| err.to_string())?;
                let conn_task = tokio::spawn(async move {
                    let _ = conn.await;
                });
                let mut bytes_sum = 0u64;
                for req_idx in 0..worker_requests {
                    let req = Request::builder()
                        .uri(format!(
                            "{DEV_PATH_PREFIX}/http-fetch/pool/{worker_id}/{req_idx}"
                        ))
                        .header("host", host.as_str())
                        .body(Full::new(Bytes::new()))
                        .expect("invariant: valid pool request");
                    let resp = sender
                        .send_request(req)
                        .await
                        .map_err(|err| err.to_string())?;
                    let bytes = resp
                        .into_body()
                        .collect()
                        .await
                        .map_err(|err| err.to_string())?
                        .to_bytes();
                    bytes_sum = bytes_sum.saturating_add(bytes.len() as u64);
                }
                drop(sender);
                let _ = conn_task.await;
                Ok::<(u64, u64), String>((worker_requests, bytes_sum))
            });
        }

        let mut total_reqs = 0u64;
        let mut total = 0u64;
        while let Some(joined) = set.join_next().await {
            let (reqs, bytes) = joined
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "http-fetch/pool-scaling".to_owned(),
                    detail: format!("pool worker panicked: {err}"),
                })?
                .map_err(|detail| MicroError::WorkerFailed {
                    brick: "http-fetch/pool-scaling".to_owned(),
                    detail,
                })?;
            total_reqs = total_reqs.saturating_add(reqs);
            total = total.saturating_add(bytes);
        }

        let _ = stop_tx.send(());
        let _ = server_handle.await;
        Ok::<(u64, u64), MicroError>((total_reqs, total))
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("pool_connections".to_owned(), serde_json::json!(pool_size));
    extra.insert("received_bytes".to_owned(), serde_json::json!(total_bytes));

    Ok(WorkerOutput {
        family: "http-fetch".to_owned(),
        case: "pool-scaling".to_owned(),
        units_completed: executed_requests,
        unit_label: "requests".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn run_decode_plain(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let documents = options.scale(30, 200);
    let raw = specimen_bytes("decode-plain");
    let mut total_chars = 0u64;
    let mut sniffed_html = 0u64;

    for _ in 0..documents {
        let mime = sniff(raw.as_ref(), "/page.html");
        if mime.starts_with("text/html") {
            sniffed_html = sniffed_html.saturating_add(1);
        }
        let text = std::str::from_utf8(&raw).map_err(|err| MicroError::WorkerFailed {
            brick: "http-fetch/decode-plain".to_owned(),
            detail: format!("UTF-8 validation failed: {err}"),
        })?;
        total_chars = total_chars.saturating_add(text.len() as u64);
    }

    let mut extra = BTreeMap::new();
    extra.insert("encoding".to_owned(), serde_json::json!("identity"));
    extra.insert("decoded_bytes".to_owned(), serde_json::json!(total_chars));
    extra.insert("sniffed_html".to_owned(), serde_json::json!(sniffed_html));

    Ok(WorkerOutput {
        family: "http-fetch".to_owned(),
        case: "decode-plain".to_owned(),
        units_completed: documents,
        unit_label: "documents".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

fn run_decode_gzip(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let documents = options.scale(20, 120);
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
    let mut scratch = Vec::with_capacity(raw.len());
    for _ in 0..documents {
        scratch.clear();
        let mut decoder = GzDecoder::new(compressed.as_slice());
        decoder
            .read_to_end(&mut scratch)
            .map_err(|source| MicroError::Io {
                context: "decoding gzip specimen".to_owned(),
                source,
            })?;
        decoded_bytes = decoded_bytes.saturating_add(scratch.len() as u64);
    }

    let mut extra = BTreeMap::new();
    extra.insert("encoding".to_owned(), serde_json::json!("gzip"));
    extra.insert(
        "compressed_bytes".to_owned(),
        serde_json::json!(compressed.len()),
    );
    extra.insert("decoded_bytes".to_owned(), serde_json::json!(decoded_bytes));

    Ok(WorkerOutput {
        family: "http-fetch".to_owned(),
        case: "decode-gzip".to_owned(),
        units_completed: documents,
        unit_label: "documents".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

fn run_decode_br(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let documents = options.scale(20, 120);
    let raw = specimen_bytes("decode-br");

    let mut compressed = Vec::new();
    let params = BrotliEncoderParams {
        quality: 4,
        ..BrotliEncoderParams::default()
    };
    {
        let mut writer = brotli::CompressorWriter::with_params(&mut compressed, 4096, &params);
        writer.write_all(&raw).map_err(|source| MicroError::Io {
            context: "encoding brotli specimen".to_owned(),
            source,
        })?;
        writer.flush().map_err(|source| MicroError::Io {
            context: "flushing brotli specimen".to_owned(),
            source,
        })?;
    }

    let mut decoded_bytes = 0u64;
    let mut scratch = Vec::with_capacity(raw.len());
    for _ in 0..documents {
        scratch.clear();
        let mut decoder = brotli_decompressor::Decompressor::new(compressed.as_slice(), 4096);
        decoder
            .read_to_end(&mut scratch)
            .map_err(|source| MicroError::Io {
                context: "decoding brotli specimen".to_owned(),
                source,
            })?;
        decoded_bytes = decoded_bytes.saturating_add(scratch.len() as u64);
    }

    let mut extra = BTreeMap::new();
    extra.insert("encoding".to_owned(), serde_json::json!("br"));
    extra.insert(
        "compressed_bytes".to_owned(),
        serde_json::json!(compressed.len()),
    );
    extra.insert("decoded_bytes".to_owned(), serde_json::json!(decoded_bytes));

    Ok(WorkerOutput {
        family: "http-fetch".to_owned(),
        case: "decode-br".to_owned(),
        units_completed: documents,
        unit_label: "documents".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

fn run_decode_zstd(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let documents = options.scale(20, 120);
    let raw = specimen_bytes("decode-zstd");
    let compressed = zstd::encode_all(raw.as_ref(), 3).map_err(|source| MicroError::Io {
        context: "encoding compressed zstd specimen".to_owned(),
        source,
    })?;
    if compressed.len() >= raw.len() {
        return Err(MicroError::WorkerFailed {
            brick: "http-fetch/decode-zstd".to_owned(),
            detail: "zstd specimen did not compress below uncompressed size".to_owned(),
        });
    }

    let mut decoded_bytes = 0u64;
    for _ in 0..documents {
        let decoded = zstd::decode_all(compressed.as_slice()).map_err(|source| MicroError::Io {
            context: "decoding zstd specimen".to_owned(),
            source,
        })?;
        if decoded.as_slice() != raw.as_ref() {
            return Err(MicroError::WorkerFailed {
                brick: "http-fetch/decode-zstd".to_owned(),
                detail: "zstd round-trip bytes differed from source specimen".to_owned(),
            });
        }
        decoded_bytes = decoded_bytes.saturating_add(decoded.len() as u64);
    }

    let mut extra = BTreeMap::new();
    extra.insert("encoding".to_owned(), serde_json::json!("zstd"));
    extra.insert("raw_bytes".to_owned(), serde_json::json!(raw.len()));
    extra.insert(
        "compressed_bytes".to_owned(),
        serde_json::json!(compressed.len()),
    );
    extra.insert("decoded_bytes".to_owned(), serde_json::json!(decoded_bytes));

    Ok(WorkerOutput {
        family: "http-fetch".to_owned(),
        case: "decode-zstd".to_owned(),
        units_completed: documents,
        unit_label: "documents".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

struct CharsetFixture {
    header: &'static str,
    bytes: Vec<u8>,
    expected_encoding: &'static str,
}

fn build_odd_charset_fixtures() -> Vec<CharsetFixture> {
    let (sjis, _, _) = encoding_rs::SHIFT_JIS.encode(
        "<!doctype html><html><head><meta charset=\"shift_jis\"></head><body><h1>東京の標本記事</h1><p>層1の決定的な文字コード変換テスト。</p></body></html>",
    );
    let (win1251, _, _) = encoding_rs::WINDOWS_1251.encode(
        "<!doctype html><html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset=windows-1251\"></head><body><h1>Кириллический заголовок</h1><p>Проверка декодирования.</p></body></html>",
    );
    let (euc_jp, _, _) = encoding_rs::EUC_JP.encode(
        "<!doctype html><html><head><meta charset=\"euc-jp\"></head><body><h1>大阪のニュース</h1><p>エンコーディング検証。</p></body></html>",
    );
    // ADR 0119 precedence fixture: UTF-8 BOM MUST override a conflicting Content-Type charset.
    let mut utf8_bom_vs_header = vec![0xEF, 0xBB, 0xBF];
    utf8_bom_vs_header.extend_from_slice(
        "<!doctype html><html><body><h1>UTF-8 BOM Precedence — Café</h1></body></html>".as_bytes(),
    );

    vec![
        CharsetFixture {
            header: "text/html; charset=shift_jis",
            bytes: sjis.into_owned(),
            expected_encoding: "Shift_JIS",
        },
        CharsetFixture {
            header: "text/html",
            bytes: win1251.into_owned(),
            expected_encoding: "windows-1251",
        },
        CharsetFixture {
            header: "text/html",
            bytes: euc_jp.into_owned(),
            expected_encoding: "EUC-JP",
        },
        CharsetFixture {
            header: "text/html; charset=windows-1252",
            bytes: utf8_bom_vs_header,
            expected_encoding: "UTF-8",
        },
    ]
}

/// Resolves encoding strictly in ADR 0119 order:
/// 1. Byte Order Mark (BOM)
/// 2. `Content-Type` header charset
/// 3. Document-declared charset (`<meta>` prescan / XML declaration via `goodfetch-encoding`)
/// 4. UTF-8 fallback
fn detect_encoding_adr_0119(header: &str, bytes: &[u8]) -> (&'static encoding_rs::Encoding, usize) {
    if let Some((enc, bom_len)) = encoding_rs::Encoding::for_bom(bytes) {
        return (enc, bom_len);
    }
    let (essence, header_charset) = content_type(header);
    if let Some(enc) =
        header_charset.and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
    {
        return (enc, 0);
    }
    let kind = if essence.contains("xml") {
        Kind::Xml
    } else {
        Kind::Html
    };
    if let Some(enc) = declared(bytes, kind) {
        return (enc, 0);
    }
    (encoding_rs::UTF_8, 0)
}

fn run_decode_odd_charsets(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let documents = options.scale(24, 120);
    let fixtures = build_odd_charset_fixtures();
    let mut decoded_chars = 0u64;
    let mut bom_overrides_verified = 0u64;

    for idx in 0..documents {
        let fixture = &fixtures[usize::try_from(idx).unwrap_or(0) % fixtures.len()];
        let _mime = sniff(&fixture.bytes, "/page.html");
        let (encoding, bom_len) = detect_encoding_adr_0119(fixture.header, &fixture.bytes);
        if encoding.name() != fixture.expected_encoding {
            return Err(MicroError::WorkerFailed {
                brick: "http-fetch/decode-odd-charsets".to_owned(),
                detail: format!(
                    "ADR 0119 charset mismatch for header `{}`: expected `{}`, got `{}`",
                    fixture.header,
                    fixture.expected_encoding,
                    encoding.name()
                ),
            });
        }
        if bom_len > 0 {
            bom_overrides_verified = bom_overrides_verified.saturating_add(1);
        }
        let (decoded, _) = encoding.decode_without_bom_handling(&fixture.bytes[bom_len..]);
        decoded_chars = decoded_chars.saturating_add(decoded.len() as u64);
    }

    let mut extra = BTreeMap::new();
    extra.insert(
        "charset_order".to_owned(),
        serde_json::json!("adr-0119-bom-header-declared-utf8"),
    );
    extra.insert("fixtures".to_owned(), serde_json::json!(fixtures.len()));
    extra.insert(
        "bom_overrides_verified".to_owned(),
        serde_json::json!(bom_overrides_verified),
    );
    extra.insert("decoded_bytes".to_owned(), serde_json::json!(decoded_chars));

    Ok(WorkerOutput {
        family: "http-fetch".to_owned(),
        case: "decode-odd-charsets".to_owned(),
        units_completed: documents,
        unit_label: "documents".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}
