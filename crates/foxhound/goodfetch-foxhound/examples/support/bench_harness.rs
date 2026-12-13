//! Shared in-memory Foxhound JSON-RPC and `Transport` helpers for on-demand
//! Foxhound lab benchmarks (`bench_auto_tier_ladder`, `bench_adr0103_readers`,
//! `bench_scale_ladder`).

use bytes::Bytes;
use goodfetch_engine::transport;
use goodfetch_fetch_tier::{Body, Headers, Sending, Sent};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{ProductVersion, Surface};
use goodfetch_test_client::Hello;
use tokio::io::AsyncWriteExt as _;

/// Single-frame in-memory HTTP response body for benchmark `Transport` impls.
pub(crate) struct FixedBody(pub(crate) Option<Bytes>);

impl Body for FixedBody {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        Box::pin(std::future::ready(Ok(self.0.take())))
    }
}

/// Builds a 200/custom-status UTF-8 HTML [`Sent`] response backed by [`FixedBody`].
pub(crate) fn sent_html(status: u16, body: String) -> Sent {
    let headers: Headers = [("content-type", "text/html; charset=utf-8".to_owned())]
        .into_iter()
        .collect();
    Sent {
        status,
        headers,
        body: Box::new(FixedBody(Some(Bytes::from(body)))),
        reused: true,
        decoded: false,
        certificate_exception: None,
        custom_tls: false,
        origin: None,
        forwarded: false,
    }
}

/// Encodes the standard Foxhound JSON-RPC `hello` request line.
pub(crate) fn hello_line() -> String {
    Hello::needing(Product::Foxhound)
        .id("hello")
        .surface(Surface::Rust)
        .with(|params| {
            params.product_version = ProductVersion::parse("1.4.0").expect("invariant: 1.4.0");
        })
        .message()
        .to_string()
}

/// Writes one newline-delimited JSON-RPC frame to an in-memory connection writer.
pub(crate) async fn send_line(writer: &mut transport::ConnectionWriter, msg: &str) {
    writer
        .write_all(msg.as_bytes())
        .await
        .expect("invariant: write line");
    writer.write_all(b"\n").await.expect("invariant: newline");
    writer.flush().await.expect("invariant: flush");
}
