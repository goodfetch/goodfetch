# Anti-Bot Upgrade Edges: `btls`/`wreq`/`wreq-util` Packaging, Rust `x402` v2 Crates, and `challenges.goodfetch.dev` Host Capacity

> **Date:** `2026-12-08` · **Tracking:** [Map #4582](https://github.com/goodfetch/goodfetch/issues/4582) / [Research #4588](https://github.com/goodfetch/goodfetch/issues/4588)
> **Repository anchor:** `origin/main` at `8eed4539e5` (all inspected manifests, vendor trees, ADRs, and `proving-ground/deploy/` files identical to `d64dc9ae5c`)
> **Verification method:** Direct inspection of Goodfetch `origin/main` files, live GitHub REST API queries, live crates.io API queries, and official upstream documentation/repositories checked on `2026-12-08`.
> **Policy bounds:** `pre-release` (`AGENTS.md`), `$0` additional recurring spend ([ADR 0076](../../../docs/adr/0076-tests-and-ci-run-on-free-tiers-and-ai-calls-go-through-the-vercel-ai-gateway.md)), strict SPDX allowlist (`license-allowlist.toml`), and no Shared-path cost ceiling changes ([ADR 0140](../../../docs/adr/0140-every-shared-per-unit-path-has-one-owner-module-a-cost-contract-of-counted-work-and-a-benchmark.md)).

---

## Executive Summary

| Question | Bottom-Line Verdict (`2026-12-08`) | Key Decision Input for Map `#4582` |
| --- | --- | --- |
| **Q1. `btls` / `wreq` / `wreq-util` (`#1624`, `#1175`)** | **Published crates: NO.** **Clean vendor refresh from upstream `main`: YES (all 4 gaps exist in upstream `main`), with heavy co-vendoring & MSRV friction.** | `btls` `0.5.6`, `wreq` `0.16.5`, and `wreq-util` `0.2.1` on crates.io remain pre-BoringSSL-`0.20260929.0` and pre-`Chrome150`. Upstream `main` already supports ML-DSA (`0x0904`–`0x0906`), `0x12e0` (`TLSEXT_TYPE_server_padding = 4832`), `0xca34` (`trust_anchors`), and `Chrome157`. Unblocking via vendor refresh today requires co-vendoring `btls`/`btls-sys`/`tokio-btls` (+ BoringSSL submodule), `wreq`, `wreq-util`, `netty`, and `http2`, forward-porting **both** Goodfetch `vendor/wreq` patches (`tls_custom_verify` and `tcp_connector`), migrating `wreq-proto` → `netty`, enabling `wreq`'s new `http2` feature, and reconciling `wreq`'s `rust-version = "1.100"` against Goodfetch's `1.97` MSRV (`1.99.0` toolchain). Waiting for `btls 0.6.0` + `wreq 0.17.0` + `wreq-util 0.2.2` keeps `#1624` in `M7` cleanly unless immediate unblocking is prioritized. |
| **Q2. Rust `x402` v2 crates (`#780`, ADR 0045)** | **Retire `x402-rs` from ADR 0045 / `#780`. Use minimal clean-room x402 v2 wire structs + bounded fuzz parsers; optionally consume `r402-evm` / `r402-svm` (`client` feature) for chain signing only inside a Foxhound-only crate.** | No official Rust SDK exists in `x402-foundation/x402`. Legacy `x402-rs 0.12.5` (`2026-01-21`) is pre-v2; its v2 workspace split (`x402-types` / `x402-chain-* 2.0.2`, `Apache-2.0`) has had no commits since `2026-07-13` and lacks Solana `upto`, `batch-settlement`, and `payment-identifier`. `qntx/r402 0.22.0` (`2026-11-28`, `MIT OR Apache-2.0`, MSRV `1.95`) is active and covers v2 `exact` + `upto` on EVM (EIP-3009/Permit2) and Solana (payment channels), plus EVM `batch-settlement`, **but** omits Cloudflare's Web Bot Auth `batch-settlement` binding, puts `deny_unknown_fields` on top-level wire structs, has single-maintainer bus factor (92.5% commits), and inherits `RUSTSEC-2026-0387` via `alloy-signer` (`crypto-bigint 0.5.5`). Clean-room v2 wire structs also align `proving-ground/src/payments/facilitator.rs` (currently stuck on v1 fields). |
| **Q3. `challenges.goodfetch.dev` host capacity & BunkerWeb** | **No host or GitHub environment is provisioned yet. BunkerWeb `v1.6.19` (`AGPL-3.0`) does NOT fit on `$0` 1 GiB `x86_64` VPS tiers or a `2 GiB` budget; it fits ONLY on `>= 8 GiB` RAM (e.g. OCI Always Free `A1.Flex` `2 OCPU / 12 GiB` `arm64`, or temporarily on the rented Hetzner `CCX53` outside quiet-benchmark windows).** | `proving-ground/deploy/` assumes Ubuntu 24.04+, `x86_64`, native hardened `systemd` (`DynamicUser=yes`), zero container runtime, and outbound `cloudflared`. Three major surprises: (1) `capd@4.0.23` is a **Bun + DuckDB** runtime (`oven/bun:1.4.4-slim`, ~100–250 MB), not a small Go/Rust binary (though it ships `workerd` exports for Cloudflare Workers Free); (2) CrowdSec with full AppSec collections uses **~300 MB** at rest (official FAQ); (3) BunkerWeb `v1.6.19` officially requires **2 vCPUs and 8 GiB RAM** minimum (NGINX + ModSecurity/CRS + Python scheduler; native apt install locks host `nginx`), so **Map `#4582`'s `>= 2 GiB` gate for BunkerWeb must be raised to `>= 8 GiB` (or `>= 4 GiB` stripped container-only with swap)**, and targeting OCI Always Free `A1.Flex` (`2 OCPU / 12 GiB`, reduced from 4 OCPU / 24 GiB) requires adding `linux-arm64` build/download support to `deploy.sh` and `proving-ground-online.yml`. |

---

## Q1. `btls` / `wreq` / `wreq-util` Packaging Path (`#1624` & `#1175`)

### 1.1 Current Goodfetch `origin/main` State (`8eed4539e5`)

Goodfetch pins the BoringSSL and `wreq` stack exactly in `Cargo.toml` (`[workspace.dependencies]` and `[patch.crates-io]`, mirrored in `fuzz/Cargo.toml`):

| Crate | Workspace Pin | Source on `origin/main` | Goodfetch Modifications & Notes |
| --- | --- | --- | --- |
| `btls`, `btls-sys`, `tokio-btls` | `=0.5.6` | crates.io (`2026-04-20`, MSRV `1.85`) | Unmodified. Linked by `goodfetch-page` (`egress_relay`) in Collie and Foxhound ([ADR 0124](../../../docs/adr/0124-collies-tls-relay-links-wreqs-boringssl-but-not-wreq-and-forwards-the-browsers-own-http2.md)), guarded by `ci/deny/collie.toml` `wrappers`. |
| `foreign-types` | `=0.5.0` | crates.io | Used by `egress_relay` for raw `btls_sys` FFI pointers (`SSL_CTX_set1_requested_trust_anchors`, `SSL_add_application_settings`, `SSL_get0_peer_application_settings`, `SSL_set_session`). |
| `http2` | `=0.5.20` | crates.io (`2026-07-28`) | `wreq`'s `h2` fork; downcast in `goodfetch-fetch-tier/src/transports/impersonated.rs:686`. |
| `wreq-proto` | `=0.2.6` | crates.io (`2026-08-22`) | Downcast in `goodfetch-fetch-tier/src/transports/impersonated.rs:699` (ADR 0127 translation point); banned in `ci/deny/collie.toml:32`. |
| `wreq` | `=0.16.1` | `vendor/wreq` (`0.16.1+goodfetch.1`, upstream `63429b4229`) | Carries **two** Goodfetch patches + `rust-version = "1.97"` override (upstream `1.98`):<br>1. **`ClientBuilder::tls_custom_verify` / `wreq::tls::CustomVerify`** (`2026-10-26`; `src/client.rs`, `src/tls.rs`, `src/tls/conn.rs`, ADR 0042; upstream PR parked per owner decision `2026-10-26`).<br>2. **`ClientBuilder::tcp_connector` / `HttpConnector::set_tcp_connector`** (`2026-11-14`; `src/client.rs:3`, `src/conn/http.rs:1`, ADR 0118 connection racing). *(Drift note: `Cargo.toml:614-622` documents only `tls_custom_verify` and omits `tcp_connector`.)* |
| `wreq-util` | `=0.2.0` | `vendor/wreq-util` (`0.2.0+goodfetch.1`, upstream `de0dc6349b`) | Carries **one** dependency bump (`zstd = "0.14.3"`, upstream `4d21e3b65d` / `wreq-util#130`, addressing `RUSTSEC-2026-0391` and `zstd-safe` `RUSTSEC-2026-0395`–`0406`) + `rust-version = "1.97"` override (upstream `1.98`). Currently provides profiles only through `Profile::Chrome149` (`crates/foxhound/goodfetch-fetch-tier/src/http_profile.rs:25`). |

Current workspace toolchain and MSRV (`origin/main`):
- `rust-toolchain.toml`: `channel = "1.99.0"` (upstream Rust stable on `2026-12-08` is `1.100.1`, released `2026-11-27`; `1.100.0` released `2026-11-12`).
- `Cargo.toml:44`: `rust-version = "1.97"` (ADR 0030: latest stable minus two).

Current ClientHello exclusions tracking the `btls 0.5.6` gap against Chrome for Testing `156.0.8078.4`:
- `crates/goodfetch-page/src/egress_relay/terminate.rs:846`: already sends **`0xca34`** (`trust_anchors`) via raw `unsafe` FFI (`btls_sys::SSL_CTX_set1_requested_trust_anchors`), but cannot send ML-DSA (`0x0904`–`0x0906`) or `0x12e0`.
- `crates/goodfetch-collie/tests/it/relay_fingerprint.rs:33,39`: excludes `SIGNATURES_NOT_SENDABLE = [0x0904, 0x0905, 0x0906]` and `EXTENSIONS_LEFT_OUT = [41, 42, 0x12e0]`.
- `crates/foxhound/goodfetch-fetch-tier/tests/it/fingerprint.rs:40-44`: excludes `UNSENDABLE_EXTENSIONS = [0xca34, 0x12e0]` and `UNSENDABLE_SIGNATURE_ALGORITHMS = [0x0904, 0x0905, 0x0906]`.
- `proving-ground/src/crawl/rungs.rs:96`: retains temporary `RELAYED_BROWSER_JA4 = "t13d1517h2_8daaf6152771_dcad5a053991"` until `#1624` lands.

### 1.2 Live Upstream Verification (`2026-12-08`)

#### A. Published crates.io releases (do NOT unblock `#1624` or `#1175`)

| Crate | Latest Published | Publish Date | Declared MSRV | `btls` / `wreq` Pin | Unblocks ML-DSA / `0x12e0` / `0xca34` / `Chrome157`? |
| --- | --- | --- | --- | --- | --- |
| `btls`, `btls-sys`, `tokio-btls` | `0.5.6` | `2026-04-20` | `1.85` | — | **No.** Release PR [`0x676e67/btls#246`](https://github.com/0x676e67/btls/pull/246) (`chore: release 0.6.0`, opened `2026-10-30`, updated `2026-11-03`) is still **open**. |
| `wreq` | `0.16.5` | `2026-11-25` | `1.98` | `btls = "0.5.6"`, `wreq-proto = "0.2.3"`, `wreq-rt = "0.2.2-rc.2"` | **No.** `0.16.x` is a maintenance branch only (adds `CertStoreBuilder::verify_host`, proxy/cookie/timeout fixes). Release PR [`0x676e67/wreq#1356`](https://github.com/0x676e67/wreq/pull/1356) (`chore: release v0.17.0`, opened `2026-10-28`) is still **open**. |
| `wreq-util` | `0.2.1` | `2026-11-10` | `1.98` | `wreq = "0.16.0"`, `zstd = "0.14.3"` | **No.** `0.2.1` is a 1-commit security release (`c4bb8e92e6`, `zstd 0.14.3` backport) and still tops out at `Profile::Chrome149`. Release PR [`0x676e67/wreq-util#114`](https://github.com/0x676e67/wreq-util/pull/114) (`chore: release v0.2.2`, updated `2026-12-04`) is still **open**. |
| `netty` | `0.2.5` | `2026-09-25` | `1.85` | — | Published, but `wreq` `main` patches `netty` to `main` (for SOCKS connector `#1441`). |
| `chromium-roots` | `0.1.3` | `2026-11-19` | `1.88` | — | Published; provides `trust_anchor_ids()` / `encoded_trust_anchor_ids()` for `0xca34`. |

#### B. Upstream `main` branches (ALL FOUR capabilities already landed!)

1. **`0x676e67/btls` `main` (`bfa08724cc`, `2026-12-02`, MSRV `1.85`):**
   - Merged PR [`#242`](https://github.com/0x676e67/btls/pull/242) (`a8a124820f`, `2026-10-30`), updating `btls-sys/deps/boringssl` to **BoringSSL `0.20260929.0`** (commit `427ec40cc8edc545253289232e885708c409e5ea`).
   - **ML-DSA (`0x0904`–`0x0906`):** BoringSSL `include/openssl/ssl.h:1237-1239` defines `SSL_SIGN_ML_DSA_44` (`0x0904`), `SSL_SIGN_ML_DSA_65` (`0x0905`), and `SSL_SIGN_ML_DSA_87` (`0x0906`); `ssl/ssl_privkey.cc:521-523` registers `"mldsa44"`, `"mldsa65"`, and `"mldsa87"` in `SSL_CTX_set1_sigalgs_list`; `btls/src/ssl/mod.rs:855-862` exposes `SslSignatureAlgorithm::{ML_DSA_44, ML_DSA_65, ML_DSA_87}`.
   - **Extension `0x12e0` (`4832`) identified and wrapped:** BoringSSL `include/openssl/tls1.h:146` defines `#define TLSEXT_TYPE_server_padding 4832` (`0x12e0`, Chrome's TLS 1.3 `EncryptedExtensions` server-padding request experiment) and `include/openssl/ssl.h:6605` exports `SSL_set_server_padding_request(SSL*, uint16_t)`. `btls/src/ssl/mod.rs:704,4956` exposes `ExtensionType::SERVER_PADDING` and safe `SslRef::set_server_padding_request(&mut self, num_bytes: u16)`.
   - **Extension `0xca34` (`trust_anchors`) wrapped safely:** `btls/src/ssl/mod.rs:671,2421,4842` exposes `ExtensionType::TRUST_ANCHORS`, `SslContextBuilder::set_requested_trust_anchors(&mut self, ids: &[u8])`, and `SslRef::set_requested_trust_anchors` (removing Goodfetch's need for raw `btls_sys::SSL_CTX_set1_requested_trust_anchors` FFI in `egress_relay/terminate.rs`).
2. **`0x676e67/wreq` `main` (`67a4205e31`, `2026-12-04`, declared MSRV `1.100`):**
   - Patches `btls`, `btls-sys`, `tokio-btls` (`main`), `http2` (`master`), and `netty` (`main`) via `[patch.crates-io]`.
   - Merged [`#1273`](https://github.com/0x676e67/wreq/commit/23001d171d): adds `TlsOptions::trust_anchors` (`0xca34`) and `chromium-roots` feature.
   - Merged [`#1362`](https://github.com/0x676e67/wreq/commit/f1fa91d65e): adds `TlsOptions::server_padding: Option<u16>` (`0x12e0` = `4832`), calling `ssl.set_server_padding_request(num_bytes)` (`Some(0)` sends the extension with a zero-byte padding request).
   - **Still lacks** both `ClientBuilder::tls_custom_verify` and `ClientBuilder::tcp_connector` (verified in `0x676e67/wreq` `src/client.rs` on `2026-12-08`).
3. **`0x676e67/wreq-util` `main` (`5bfc992988`, `2026-12-04`, declared MSRV `1.98`):**
   - Merged `Chrome150`–`Chrome152` (`#107`), `Chrome153` (`#115`), `Chrome154` (`#120`), `Firefox152` (`#122`), and **`Chrome157`** ([`#136`](https://github.com/0x676e67/wreq-util/pull/136), commit `2c8eb9bfad`, `2026-12-01`). Note `Chrome156` ([`#132`](https://github.com/0x676e67/wreq-util/pull/132)) remains an open PR.
   - `src/emulate/profile/chrome/tls.rs` defines `NEW_SIGALGS_LIST` beginning with `"mldsa44:mldsa65:mldsa87:..."` and `sorted_trust_anchors()` (`0xca34`) backed by `chromium-roots`. `Chrome157` leaves `server_padding` (`0x12e0`) off by default (matching Chromium launched with `--disable-field-trial-config`), while `TlsOptions::server_padding(Some(0))` lets Goodfetch mirror field-trial ClientHellos when needed.
   - Pins unreleased upstream revisions of `wreq`, `btls`, `http2`, and `netty` in its own `[patch.crates-io]`.

### 1.3 Exact Breaking API Changes & Blockers for a Vendor Refresh

If Goodfetch refreshes from upstream `main` before `btls 0.6.0` / `wreq 0.17.0` / `wreq-util 0.2.2` publish to crates.io, **every** item below must be handled in the same pull request:

1. **Multi-crate co-vendoring scope (`links = "boringssl"` + `deny.toml` no-git policy):** Because `deny.toml` sets `[sources] unknown-git = "deny"` (ADR 0042 uses path patches in `vendor/` rather than git deps), refreshing today requires vendoring **five** upstream repositories in sync: `btls` (including `btls-sys` + BoringSSL `0.20260929.0` submodule ~5 MB + `tokio-btls`), `wreq`, `wreq-util`, `netty` (past `0.2.5`, needed by `wreq#1441`), and `http2` (past `0.5.20`).
2. **MSRV gap (`1.97` workspace / `1.99.0` toolchain vs. `wreq` `1.100`):** [`wreq#1443`](https://github.com/0x676e67/wreq/pull/1443) (`6ebb3cec5a`, `2026-11-27`) raised `wreq`'s `rust-version` to **`1.100`** (under `wreq`'s rolling latest-minus-one policy against Rust `1.100.1`). Even if Goodfetch advances `rust-toolchain.toml` to `1.100.1`, ADR 0030 sets Goodfetch's MSRV to latest stable minus two (`1.98`), so `vendor/wreq/Cargo.toml` must either lower `rust-version` (after verifying no Rust `1.100`-only API is used) or wait until Rust `1.102`.
3. **Breaking API changes impacting Goodfetch callsites:**
   - **`wreq-proto` & `wreq-rt` removed → replaced by `netty`:** Breaks `crates/foxhound/goodfetch-fetch-tier/src/transports/impersonated.rs:699` (`error.downcast_ref::<wreq_proto::Error>()`, ADR 0127 translation point + pin-change test) and requires replacing `wreq-proto` / `wreq-rt` with `netty` in `Cargo.toml` and `ci/deny/collie.toml`.
   - **`wreq#1373` (`dc55aa8ec1`): `http2` is now an opt-in Cargo feature:** `Cargo.toml:300` currently specifies `wreq = { default-features = false, features = ["tokio-rt"] }`; `"http2"` must be added explicitly or HTTP/2 is compiled out.
   - **`wreq#1449` (`77c73d8ff6`): `ClientBuilder::tls_cert_verification` renamed to `tls_verify`** (and `#1460` skips X.509 verification when `false`). Also removed per `wreq#1356` semver check: `ClientBuilder::timer`, `ClientBuilder::executor`, and `wreq::dns::GaiResolver`.
   - **`wreq#1371` (`f296f4d215`) + `btls#248` (`5ec1c113a0`):** Explicit TLS 1.3 cipher options and `EchGreaseSizeInfo` policy (`Rfc9849` renamed to `Nss3127`), affecting `#1175`'s `TlsOptions` builder.
   - **`wreq#1446` (`d10177ce1b`):** WebSocket moved from `wreq` to `wreq-util` (`ws` feature) — zero impact on Goodfetch (CDP uses `tokio-tungstenite` directly).
   - **Forward-porting Goodfetch's two `vendor/wreq` patches:** Both `ClientBuilder::tls_custom_verify` (`CustomVerify` in `src/client.rs`, `src/tls.rs`, `src/tls/conn.rs`) and `ClientBuilder::tcp_connector` (`src/client.rs`, `src/conn/http.rs`, now sitting on `netty`'s connector layer) must be re-applied cleanly.
   - **`egress_relay/terminate.rs` changes:** Map `0x0904`/`0x0905`/`0x0906` to `"mldsa44"`/`"mldsa65"`/`"mldsa87"` in `signature_name()`, add `0x12e0` (`ExtensionType::SERVER_PADDING`, wiring `ssl.set_server_padding_request(...)`) to `BORINGSSL_EXTENSIONS`, optionally replace raw FFI `SSL_CTX_set1_requested_trust_anchors` with `builder.set_requested_trust_anchors()`, and remove `EXTENSIONS_LEFT_OUT`/`SIGNATURES_NOT_SENDABLE` and `RELAYED_BROWSER_JA4`.
4. **Pending upstream API churn:** Open PRs [`btls#252`](https://github.com/0x676e67/btls/pull/252) (`feat(tokio-btls)!: chain async handshakes from btls types`) and [`btls#263`](https://github.com/0x676e67/btls/pull/263) (`sync-boring-20261201`) are still open against `btls 0.6.0`.

### 1.4 Recommendation for Q1

- **Default path (lowest churn, matches `#1624`'s `M7` milestone):** Wait for upstream crates.io releases `btls 0.6.0` (`btls#246`), `wreq 0.17.0` (`wreq#1356`), and `wreq-util 0.2.2` (`wreq-util#114`). Once published, Goodfetch drops `vendor/wreq-util` entirely (moving `wreq-util` to crates.io), avoids vendoring `btls-sys` (~5 MB BoringSSL), `netty`, and `http2`, and keeps only `vendor/wreq` (until upstream accepts `tls_custom_verify` and `tcp_connector`).
- **Immediate unblock path (if `#1624` or `#1175` cannot wait for upstream releases):** Take a single synchronized vendor snapshot pinned to `btls@bfa08724cc`, `wreq@67a4205e31`, `wreq-util@5bfc992988`, `netty@c8f9c94a69`, and `http2@ddb99c6db7` (verifying `wreq` compiles on `1.97`–`1.99` after lowering `rust-version` metadata), forward-port `tls_custom_verify` and `tcp_connector`, update `impersonated.rs` for `netty` + `http2` feature, and close all four gaps (`0x0904`–`0x0906`, `0x12e0`, `0xca34`, `Chrome157`) immediately.
- **Immediate housekeeping (independent of upgrade timing):** Update `Cargo.toml:614-622` to document that `vendor/wreq` also carries `ClientBuilder::tcp_connector` (added `2026-11-14`).

---

## Q2. Rust `x402` v2 Crates vs. Clean-Room Wire Types (`#780` & ADR 0045)

### 2.1 Official Linux Foundation `x402` v2 Baseline & Local Drift

Verified directly in [`x402-foundation/x402`](https://github.com/x402-foundation/x402) (`Apache-2.0`, pushed `2026-12-08`):
- **Official SDK languages:** `typescript/`, `python/`, `go/`, and `java/` only — **there is no official Rust SDK in `x402-foundation/x402`**.
- **Canonical v2 HTTP transport (`specs/transports-v2/http.md`, `specs/x402-specification-v2.md`):**
  - Headers: `PAYMENT-REQUIRED` (402 response, base64 JSON `PaymentRequired`), `PAYMENT-SIGNATURE` (client retry, base64 JSON `PaymentPayload`), `PAYMENT-RESPONSE` (settlement receipt, base64 JSON `SettleResponse`).
  - Schema changes from v1 → v2: `x402Version: 2`; `accepts[].amount` (replaces v1 `maxAmountRequired`); `PaymentPayload` wraps `{ x402Version, accepted, payload, resource?, extensions? }` (replacing v1 top-level `scheme`/`network`); CAIP-2 `network` identifiers (`eip155:8453`, `solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp`); structured `extensions` object including `payment-identifier` (`specs/extensions/payment_identifier.md`).
  - Schemes under `specs/schemes/`: `exact` (EVM EIP-3009 + Permit2; SVM SPL/Token-2022), `upto` (EVM Permit2; SVM payment channels), `batch-settlement` (Cloudflare credit-backed Web Bot Auth binding `scheme_batch_settlement_cloudflare.md`, EVM, SVM), and `auth-capture`.
- **Important local drift discovered on `origin/main`:** Goodfetch's `proving-ground/src/payments/facilitator.rs:34-66` currently defines **v1-era field names** (`maxAmountRequired` instead of `amount`, top-level `scheme`/`network`/`paymentId` on `PaymentPayload` instead of `accepted` + `extensions["payment-identifier"]`). Ticket `#780` (and its Proving ground fixture) must upgrade `proving-ground/src/payments/` to x402 v2 wire shapes.

### 2.2 Live Survey of Rust `x402` Crates (`2026-12-08`)

Every crate below was verified live via the crates.io API (`https://crates.io/api/v1/crates/<name>`) and its GitHub repository on `2026-12-08`:

| Crate / Family | Repo | Verified SPDX License | Latest crates.io Version & Date | Last Git Commit | MSRV / Edition | x402 v2 Coverage | Key Gaps & Risks for Goodfetch |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **`x402-rs`** *(legacy monolith)* | `x402-rs/x402-rs` | `Apache-2.0` | `0.12.5` (`2026-01-21`) | Superseded by workspace split | unset | **Pre-v2** (v1 only) | Effectively archived crate name; superseded by `x402-types` 2.x. |
| **`x402-types`, `x402-chain-eip155`, `x402-chain-solana`, `x402-reqwest`** | [`x402-rs/x402-rs`](https://github.com/x402-rs/x402-rs) | `Apache-2.0` | `2.0.2` (`2026-07-12` / `07-13`) | `2026-07-13` *(~5 months stale)* | `1.93.0` / `2024` | v1 + v2 `exact` (EVM EIP-3009 & Permit2; Solana SPL/Token-2022); v2 `upto` on EVM (Permit2) | **No Solana `upto`**, **no `batch-settlement`** (neither EVM nor Cloudflare), **no `payment-identifier` extension**; 10+ unmerged PRs/issues (`#140`, `#142`, `#146`, `#147` Solana tx-version bug); single maintainer (`ukstv`, 925/949 commits). |
| **`r402-protocol`, `r402-evm`, `r402-svm`, `r402-extensions`, `r402-client`, `r402-http`** | [`qntx/r402`](https://github.com/qntx/r402) | **`MIT OR Apache-2.0`** *(both `LICENSE-MIT` and `LICENSE-APACHE` present)* | `0.22.0` (`2026-11-28`) | `2026-12-06` *(pushed `2026-12-08`)* | `1.95` / `2024` | **v2 full wire types**, EVM `exact` (EIP-3009 + Permit2), EVM `upto` (Permit2 + EIP-2612), EVM `batch-settlement` + `auth-capture`, **Solana `exact` + `upto` payment channels**, `payment-identifier` extension | **No Cloudflare `batch-settlement` binding** (`0` hits in repo); `#[serde(deny_unknown_fields)]` on `PaymentRequired` & `PaymentPayload` risks rejecting forward-compatible servers; rapid `0.x` churn (`0.16` → `0.22` in ~3.5 months); single dominant maintainer (`gitctrlx`, 456/493 commits = 92.5%); `r402-evm` `alloy-signer 2.4–2.6` pulls `crypto-bigint 0.5.5` (`RUSTSEC-2026-0387`). |
| **`solana-pay-kit`** | [`solana-foundation/pay-kit`](https://github.com/solana-foundation/pay-kit) | `MIT` | `0.2.0` (`2026-07-01`, 53 dl); Git at `0.10.0` (`2026-12-07`) | `2026-12-07` | unset / `2021` | Solana-only x402 (`exact`, `upto`, `batch`) + MPP | **Solana-only (no EVM)**; crates.io badly behind Git (`0.2.0` vs `0.10.0`); unconditionally pulls `reqwest 0.12.28` + `tokio full` (conflicts with Goodfetch's vendored `reqwest 0.13.5`). |
| **`x402-kit` / `x402-core`** | `bitrouter/x402-kit` (formerly `AIMOverse/x402-kit`) | `MIT` | `2.5.0` (`2026-03-18`) | `2026-03-19` *(~9 months stale)* | unset | Pre-LF foundation v2 (`2026-04-02`) | Dormant since March 2026; misses LF v2 `upto` / `batch-settlement` / `payment-identifier`. |
| **`x402` (`0.1.0`), `x402-sdk` (`0.3.0`), `pay-kit` (`WyattAu/pay-kit` `0.1.4`)** | various | `MIT` / `Apache-2.0` / `MIT OR Apache-2.0` | `2025-02` to `2026-11-02` | low activity | various | Minimal / incomplete | Unproven prototypes (<1k downloads); do not cover full v2 scheme matrix. |

### 2.3 Dependency, Advisory, and Product-Boundary Analysis

Three Goodfetch-specific invariants decisively shape the choice:
1. **Collie vs. Foxhound boundary (ADRs 0087, 0088):** Paid fetches are **Foxhound-only**. `goodfetch-protocol` is linked by **both** Collie and Foxhound and currently has only 7 lean dependencies (`data-encoding`, `jiff`, `psl`, `schemars`, `serde`, `serde_json`, `thiserror`). Adding `r402-protocol` (which adds `base64`, `compact_str`, `rust_decimal`, `serde_with`) or any chain crate to `goodfetch-protocol` would pollute Collie's dependency graph and binary budget unnecessarily.
2. **Mandatory fuzzing & forward compatibility (`#780`, ADR 0067):** `#780` requires fuzz targets (`cargo fuzz check` + replaying `#[test]`s) on the x402 payment payload parsers. `r402-protocol`'s `PaymentRequired` and `PaymentPayload` carry `#[serde(deny_unknown_fields)]` (`crates/r402-protocol/src/payment/required.rs:10`, `payload.rs:9`), which is brittle against real servers emitting new optional fields under x402 v2 (e.g., Cloudflare Monetization Gateway or future extension metadata). Owning ~250–350 lines of clean-room v2 wire structs gives Goodfetch bounded base64/JSON size limits, `data-encoding` reuse (already in `Cargo.toml`), strict-vs-tolerant field control, and direct fuzz-target ownership.
3. **Crypto advisory reality (`RUSTSEC-2026-0387` & `RUSTSEC-2026-0620`):**
   - Verified in `qntx/r402/deny.toml:10-30` (`2026-12-06`): **`alloy-signer` (`2.4`–`2.6`) currently pulls `k256` / `elliptic-curve 0.13.8` → `crypto-bigint 0.5.5` (`RUSTSEC-2026-0387`, constant-time timing variability)** because no `alloy` release on `elliptic-curve 0.14` exists yet. Goodfetch's `Cargo.toml:66-73` explicitly avoids `crypto-bigint 0.5` (holding `crypto-bigint 0.7.11` in `Cargo.lock`)! This affects **both** `r402-evm` and direct `alloy-signer` usage — unless `#780` either (a) accepts a scoped `deny.toml` ignore on `RUSTSEC-2026-0387` until `alloy` upgrades to `elliptic-curve 0.14`, or (b) constructs EIP-712 digests with `alloy-sol-types` + signs directly with a `crypto-bigint 0.7`-backed `k256 0.14` signer.
   - `RUSTSEC-2026-0620` (`curve25519-dalek 4.1.3` via `ed25519-dalek 2.2` / `solana 3.x`) affects only the nightly AVX-512 backend; `curve25519-dalek 4.1.3` is already in Goodfetch's `Cargo.lock` via `web-bot-auth 0.7.0`.

### 2.4 Recommendation for Q2

1. **Amend ADR 0045 and `#780` to drop `x402-rs` (both `0.12.5` and dormant `2.0.2`).** Goodfetch should not depend on a 5-month-stalled crate that lacks Solana `upto`, `batch-settlement`, and `payment-identifier`.
2. **Own minimal clean-room x402 v2 wire types + header codec** (~250–350 LOC, pure `serde` + `serde_json` + `data-encoding`, zero new third-party dependencies):
   - Place them in either a tiny internal crate `crates/goodfetch-x402-wire` (shared between `crates/foxhound/goodfetch-paid-fetch` and `proving-ground`, keeping Collie's dependency tree at zero) or behind no extra deps in `goodfetch-protocol` if contract/schema export needs them.
   - Upgrade `proving-ground/src/payments/facilitator.rs` to those same v2 structs so the Proving ground and Foxhound share one canonical, fuzz-tested v2 wire parser (`PAYMENT-REQUIRED`, `PAYMENT-SIGNATURE`, `PAYMENT-RESPONSE`, `x402Version: 2`, `amount`, `accepted`, `extensions["payment-identifier"]`).
3. **Chain signing & settlement-proof layer (inside Foxhound-only `crates/foxhound/goodfetch-paid-fetch`, banned from Collie):**
   - **Cloudflare `batch-settlement` binding (`scheme_batch_settlement_cloudflare.md`):** Must be implemented in-house either way, reusing Goodfetch's already-pinned `web-bot-auth 0.7.0`.
   - **ADR 0045 finalized-chain exactly-once proofs** (`authorizationState`/`validBefore`, Permit2 `nonceBitmap`/deadline, Solana `lastValidBlockHeight`): Must be implemented in-house either way (no Rust crate provides them).
   - **EVM `exact` (EIP-3009 + Permit2) / `upto` (Permit2) and Solana `exact` / `upto` (payment channels):** Two clean options for `#780`'s spec grilling:
     - **Option A (Recommended for speed & spec parity):** Depend selectively on **`r402-evm = { version = "0.22", default-features = false, features = ["client"] }`** and **`r402-svm = { version = "0.22", default-features = false, features = ["client"] }`** (`MIT OR Apache-2.0`, MSRV `1.95`) strictly behind an internal adapter boundary in `goodfetch-paid-fetch` (never exposing `r402` types publicly and never using `r402-http`/`r402-protocol`'s `deny_unknown_fields` parser at the HTTP boundary). This avoids hand-rolling Permit2 witness structs and Solana payment-channel instructions while keeping `r402` replaceable.
     - **Option B (Zero `r402` dependency / avoids `RUSTSEC-2026-0387` if using `k256 0.14`):** Implement EIP-3009 + Permit2 signing directly with `alloy-primitives` / `alloy-sol-types` (plus `k256 0.14` or `alloy-signer`) and Solana SPL/Token-2022 + payment-channel signing directly with `solana-* 3.x`. More code to maintain (~1,200–1,800 LOC), zero single-maintainer `0.x` SDK churn.

---

## Q3. `challenges.goodfetch.dev` Target Host Capacity & Systemd/Container Constraints

### 3.1 Verified Repository Contract (`origin/main` `8eed4539e5`)

Direct inspection of all 11 files in `proving-ground/deploy/`, `.github/workflows/proving-ground-online.yml`, `proving-ground/tests/it/online/deploy.rs`, `docs/adr/0025*`, `docs/adr/0032*`, `docs/adr/0076*`, `docs/adr/0135*`, and `docs/testing/` establishes six hard facts:

1. **No host or GitHub environment is provisioned yet:**
   - `gh api repos/goodfetch/goodfetch/environments` returns `{"total_count": 0, "environments": []}` — the `proving-ground-online` environment has not been created yet.
   - `.github/workflows/proving-ground-online.yml` is currently **disabled** in Actions settings ([ADR 0135](../../../docs/adr/0135-while-the-repository-is-private-the-owners-machine-runs-the-pull-request-tier-in-a-throwaway-linux-vm-and-private-fuzzing-nightly.md) note of `2026-11-26`), runs only on release tags (`vX.Y.Z` / `vX.Y.Z-rc.N`), and requires owner approval under `proving-ground-online`.
2. **Host specification (`proving-ground/deploy/README.md:44-46`):**
   - *"Any Ubuntu 24.04 (or later) machine with systemd, `curl` and root SSH by key."*
   - Zero inbound ports opened except SSH; all public HTTPS traffic for `challenges.goodfetch.dev` enters via an outbound named Cloudflare Tunnel (`goodfetch-cloudflared.service`, Cloudflare free plan) routing to `127.0.0.1` loopback services (`cloudflared.yml`).
3. **Architecture is currently hardcoded to `x86_64` (`linux-amd64`):**
   - `.github/workflows/proving-ground-online.yml:27` builds `goodfetch-proving-ground` on `ubuntu-24.04` (`x86_64`).
   - `proving-ground/deploy/deploy.sh:19,86,98` downloads pinned SHA-256 `cloudflared-linux-amd64` (`2026.10.7`) and `anubis-1.28.2-linux-amd64.tar.gz`.
4. **Pure native hardened `systemd` deployment — zero container runtime assumed:**
   - `deploy.sh` packs `/opt/goodfetch-proving-ground/`, `/etc/goodfetch-proving-ground/` (mode `700`/`600`), and `/etc/systemd/system/*.service` into one tarball over SSH.
   - Every existing unit (`goodfetch-proving-ground.service`, `goodfetch-anubis.service`, `goodfetch-cloudflared.service`) runs with `DynamicUser=yes`, `NoNewPrivileges=yes`, `ProtectSystem=strict`, `ProtectHome=yes`, `PrivateTmp=yes`, `PrivateDevices=yes`, and `CapabilityBoundingSet=`.
   - `deploy.sh` installs neither Docker, Podman, Bun, Node, nor third-party `apt` repositories.
5. **External free-tier edge offload already exists as a pattern:**
   - `proving-ground/deploy/botid/` deploys Vercel BotID Basic onto Vercel Hobby (`botid.goodfetch.dev`, `$0`), forwarding signed verdicts (`x-proving-ground-edge`) to `challenges.goodfetch.dev/botid/verify`.
6. **Contract tests enforce exact alignment:**
   - `proving-ground/tests/it/online/deploy.rs` asserts exact `cloudflared.yml` ingress entries, `online.toml` secret propagation into `.github/workflows/proving-ground-online.yml`, and systemd unit bindings.

### 3.2 Component-by-Component Runtime, License & Memory Audit (`2026-12-08`)

| Service | Primary Source & Latest Version | Verified License | Runtime / Packaging | Native `systemd` `DynamicUser`? | Expected Idle / Active RAM | Critical Findings |
| --- | --- | --- | --- | --- | --- | --- |
| **`goodfetch-proving-ground`** | Local workspace (`--copy online`) | `MIT OR Apache-2.0` | Static Rust binary (`127.0.0.1:8920`) | Yes (already shipped) | ~20–50 MB | Seeded page server + server-side verdict oracle. |
| **`cloudflared`** | `cloudflare/cloudflared` (`2026.10.7`) | `Apache-2.0` | Static Go binary | Yes (already shipped) | ~30–60 MB | Outbound Cloudflare Tunnel; 0 inbound ports. |
| **`Anubis`** | [`TecharoHQ/anubis`](https://github.com/TecharoHQ/anubis) (`v1.28.2` stable; `v1.29.0-pre1`, `2026-12-05`) | `MIT` | Static Go binary (`127.0.0.1:8923`) | Yes (already shipped) | ~20–50 MB | Upgrade from `1.28.2` to `1.29.0` once stable tag cuts. |
| **`GoAway`** | [`git.gammaspectra.live/git/go-away`](https://git.gammaspectra.live/git/go-away) (`v0.7.0`, commits `2026-10-24`) | `MIT` | Static Go binary | Yes | ~20–50 MB | Lightweight HTTP reverse proxy; no release binaries on `v0.7.0` tag (build in CI workflow). |
| **`xcaddy` bundle** (`Coraza` + OWASP CRS + `Cerberus` + `caddy-defender`) | [`corazawaf/coraza-caddy`](https://github.com/corazawaf/coraza-caddy) (`Apache-2.0`), [`sjtug/cerberus`](https://github.com/sjtug/cerberus) (`MIT/Apache-2.0`), [`JasonLovesDoggo/caddy-defender`](https://github.com/JasonLovesDoggo/caddy-defender) (`MIT`) | `MIT` / `Apache-2.0` | Single compiled Go binary (built via `xcaddy` in CI) | Yes | ~80–180 MB | OWASP CRS ruleset compiled into memory; single loopback listener with path routing. |
| **`Iocaine`** | [`crates.io/crates/iocaine`](https://crates.io/api/v1/crates/iocaine) (`v3.6.0`, `2026-11-13`) | `MIT` | Static Rust binary | Yes | ~15–40 MB | AI tarpit / maze server. |
| **`HellPot`** | [`yunginnanet/HellPot`](https://github.com/yunginnanet/HellPot) (`2025-12-19`) | `MIT` | Static Go binary | Yes | ~10–30 MB | Slow-drip HTTP honeypot. |
| **`CrowdSec` + AppSec** | [`crowdsecurity/crowdsec`](https://github.com/crowdsecurity/crowdsec) (`v1.8.3`, `2026-12-07`) | `MIT` | Go binary (`crowdsec.service` + LAPI + AppSec) | Needs `/etc/crowdsec` + `/var/lib/crowdsec` state | **100 MB base; ~300 MB at rest with AppSec + scenarios** *(official CrowdSec FAQ)* | Official minimum: 1 CPU, 100 MB free RAM, 1 GB disk; scales to ~300 MB at rest with AppSec collections loaded. |
| **`capd@4.0.23`** | [`tiagozip/cap`](https://github.com/tiagozip/cap) (`capd@4.0.23`, `2026-11-30`) | `Apache-2.0` | **Surprise: `oven/bun:1.4.4-slim` + `@duckdb/node-api` (`libduckdb.so`) + `elysia` + `maxmind` + `re2js`** *(NOT a small static binary!)* | **No** without installing Bun + `node_modules` OR running container `tiago2/cap:4.0.23` | ~100–250 MB | **`capd/package.json` ships `#platform`/`#db` `workerd` exports**: can be deployed off-host on **Cloudflare Workers Free (`$0`)** (mirroring `botid/` on Vercel Hobby), eliminating Bun/DuckDB RAM and container requirements from the VPS! |
| **Subtotal — Core Rung 2 stack (excl. BunkerWeb)** | — | Permissive (`MIT` / `Apache-2.0`) | 8 services (7 if `capd` runs on Cloudflare Workers) | Pure native `systemd` if `capd` is offloaded | **~400–910 MB** (or **~300–660 MB** with `capd` on Workers) + **~150–250 MB OS** = **~550 MB–1.16 GiB** | Already **exceeds or crowds a 1 GiB RAM VPS** once OS + page cache + request bursts are counted. |
| **`BunkerWeb v1.6.19`** *(optional, isolated unmodified)* | [`bunkerity/bunkerweb`](https://github.com/bunkerity/bunkerweb) (`v1.6.19`, `2026-12-03`) | **`AGPL-3.0`** | NGINX + ModSecurity v3 + OWASP CRS + Lua/OpenResty + Python scheduler (`bunkerweb-scheduler`) + optional Redis & UI | **Linux apt install locks host `nginx`** & installs 4 units; **AIO container (`bunkerity/bunkerweb-all-in-one:1.6.19`, UID 101)** requires Docker or rootless Podman | **Official minimum: 2 vCPUs & 8 GiB RAM** *(4 vCPUs / 16 GiB prod)*; stripped (`SERVICE_UI=no`, `SERVICE_API=no`, `USE_REDIS=no`, `USE_MODSECURITY_GLOBAL_CRS=yes`) still spikes **~400–750+ MB** during ModSecurity CRS reloads | Official `docs/quickstart-guide.md` explicitly recommends **2 vCPUs / 8 GiB RAM minimum** and `USE_MODSECURITY_GLOBAL_CRS=yes` for low-RAM hosts. Running isolated unmodified AIO container under rootless Podman on `127.0.0.1` avoids mutating host `nginx` and maintains a clean `AGPL-3.0` network boundary. |

### 3.3 `$0` Additional-Spend Target Host Matrix (ADR 0076)

Verified on `2026-12-08` against ADR 0076, ADR 0135, `docs/testing/benchmarking-host-contract.md`, and live official cloud free-tier specifications:

| Host Candidate (`$0` Additional Spend) | Verified Capacity (`2026-12-08`) | Arch / Runtime Match | Core Rung 2 Stack Fits? | Isolated `BunkerWeb v1.6.19` Fits? | Constraints & Tradeoffs |
| --- | --- | --- | --- | --- | --- |
| **1. Oracle Cloud Always Free `VM.Standard.A1.Flex`** ([OCI Always Free Docs](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm)) | **2 OCPUs, 12 GiB RAM** continuously free (`1,500 OCPU-hr` + `9,000 GB-hr/mo`; reduced from earlier 4 OCPU / 24 GiB limit), 200 GB free block storage | **`arm64` (`aarch64`)** — requires adding `arm64` build/download paths to `proving-ground-online.yml` & `deploy.sh` | **Yes** (massive headroom) | **Yes** — exceeds BunkerWeb's official 2 vCPU / 8 GiB minimum (`arm64` officially supported by BunkerWeb AIO & Linux packages) | Home-region A1 provisioning capacity can be scarce (retry or PAYG-upgraded `$0`-usage account); 7-day idle reclamation policy if CPU/RAM stay below 20% (mitigated naturally or via periodic live-check traffic); requires installing rootless Podman for BunkerWeb AIO (and `capd` if not on Workers). |
| **2. Oracle Cloud `VM.Standard.E2.1.Micro` (up to 2 VMs)** or **GCP Always Free `e2-micro` (1 VM)** | **1 GiB RAM**, 1/8 OCPU (OCI) or 2 shared vCPUs (GCP, US regions, 1 GB/mo NA egress) | `x86_64` (matches current `deploy.sh`) | **Tight / OOM risk** on 1 VM (fits only if `capd` is offloaded to Workers and CrowdSec AppSec is trimmed or split across OCI's 2nd `E2.1.Micro`) | **No** — 1 GiB RAM cannot hold NGINX + ModSecurity/CRS + Python scheduler + core stack | Hard OOM ceiling; unsuitable for BunkerWeb. |
| **3. Already-rented Hetzner Cloud `CCX53`** (ADR 0076 note `2026-11-26`) | **32 dedicated vCPUs, 128 GiB RAM**, 600 GB NVMe + 500 GB volume, Ubuntu `26.04`, systemd + rootless Podman | `x86_64` (matches `deploy.sh` today) | **Yes** (trivial footprint) | **Yes** (trivial footprint) | **Two hard caveats:** (a) **temporary** — deleted when the owner ends the implementation rental (ADR 0076 / ADR 0135); (b) **quiet-host & security isolation** — `docs/testing/benchmarking-host-contract.md` requires an idle host for `strict-exclusive` `goodfetch-bench` runs (so Rung 2 units must stop during benchmark windows), and co-locating internet-reachable services on the gate host that holds a repo write token requires strict network/user compartmentalization. |
| **4. Hypothetical `2 GiB` VPS** *(Map `#4582` prior threshold)* | 1–2 vCPUs, **2 GiB RAM** | Either | **Yes** (~0.6–1.1 GiB used) | **No / fragile** — OS (~200 MB) + core stack (~400–700 MB with CrowdSec AppSec) + BunkerWeb ModSecurity CRS reload spike (~500–750 MB) saturates 2 GiB and sits 4× below BunkerWeb's official 8 GiB minimum | **Revise Map `#4582`'s `>= 2 GiB` threshold upward.** |

### 3.4 Recommendation for Q3

1. **Raise the BunkerWeb host RAM gate in Map `#4582` from `>= 2 GiB` to `>= 8 GiB` recommended (minimum `>= 4 GiB` stripped with swap and `USE_MODSECURITY_GLOBAL_CRS=yes`, `SERVICE_UI=no`, `SERVICE_API=no`, `USE_REDIS=no`).** Under `2 GiB` RAM, keep `BunkerWeb` **off** and rely on `xcaddy` (`Coraza + OWASP CRS + Cerberus + caddy-defender`) + `CrowdSec AppSec` + `Anubis` + `GoAway` + `Iocaine` + `HellPot`.
2. **Offload `capd@4.0.23` to Cloudflare Workers Free (`$0`)** using `capd`'s built-in `workerd` exports (the same pattern `proving-ground/deploy/botid/` already uses on Vercel Hobby), avoiding Bun + DuckDB (~100–250 MB) on the Proving ground VPS.
3. **Target host selection (`$0` additional spend, owner decision at provisioning):**
   - **Recommended permanent `$0` target:** **Oracle Cloud Always Free `VM.Standard.A1.Flex` (`2 OCPUs / 12 GiB RAM`, Ubuntu 24.04 `arm64`)** — the only permanent `$0` cloud VM class with enough RAM (`12 GiB`) to run the entire Rung 2 core stack **and** an isolated unmodified `bunkerity/bunkerweb-all-in-one:1.6.19` container under rootless Podman (loopback-only behind `cloudflared`). Requires updating `.github/workflows/proving-ground-online.yml` and `proving-ground/deploy/deploy.sh` to support `linux-arm64` artifacts and an optional rootless Podman systemd unit for `BunkerWeb`.
   - **Interim staging option (zero new accounts while CCX53 is rented):** Run `challenges.goodfetch.dev` on the existing Hetzner `CCX53` only if the owner approves co-location **with** an automated stop/start hook around `strict-exclusive` `goodfetch-bench` runs and strict loopback/unprivileged isolation — understanding it must migrate before the CCX53 rental ends.
   - **Fallback if staying strictly `x86_64` on a `1 GiB` `$0` VPS (`E2.1.Micro` / `e2-micro`):** Drop `BunkerWeb`, offload `capd` to Cloudflare Workers, and keep `CrowdSec` either slimmed down or placed on OCI's second `E2.1.Micro` VM.

---

## Primary Sources Index

### Goodfetch Repository (`origin/main` `8eed4539e5`)
- `Cargo.toml` (workspace pins, MSRV `1.97`, `[patch.crates-io]` vendor rules), `Cargo.lock`, `rust-toolchain.toml` (`1.99.0`), `license-allowlist.toml`, `deny.toml`, `ci/deny/collie.toml`, `fuzz/Cargo.toml`
- `vendor/wreq/src/{client.rs,tls.rs,tls/conn.rs,conn/http.rs}` and `vendor/wreq-util/Cargo.toml`
- `crates/goodfetch-page/src/egress_relay/terminate.rs`, `crates/goodfetch-collie/tests/it/relay_fingerprint.rs`, `crates/foxhound/goodfetch-fetch-tier/src/{http_profile.rs,transports/impersonated.rs}`, `crates/foxhound/goodfetch-fetch-tier/tests/it/fingerprint.rs`, `proving-ground/src/crawl/rungs.rs`
- `proving-ground/src/payments.rs` & `proving-ground/src/payments/facilitator.rs`
- `proving-ground/deploy/{README.md,deploy.sh,online.toml,cloudflared.yml,goodfetch-proving-ground.service,goodfetch-anubis.service,goodfetch-cloudflared.service,botid/*}`, `.github/workflows/proving-ground-online.yml`, `proving-ground/src/online.rs`, `proving-ground/tests/it/online/deploy.rs`
- ADRs: `0025`, `0032`, `0042`, `0045`, `0076`, `0124`, `0135`; `docs/testing/{benchmarking-host-contract.md,free-tiers-and-local-secrets.md,suites-commands-and-time-budgets.md,flaky-tests-and-live-checks.md}`
- Issues: `#168`, `#779`, `#780`, `#1175`, `#1624`, `#4582`, `#4588`

### Live External Primary Sources (Verified `2026-12-08`)
- **Q1 (`btls`/`wreq`/`wreq-util`/BoringSSL/Rust):**
  - `0x676e67/btls` (`v0.5.6`, `main@bfa08724cc`, PRs `#242`, `#246`, `#248`, `#252`, `#257`, `#263`); `google/boringssl@427ec40cc8` (`include/openssl/tls1.h`, `include/openssl/ssl.h`, `ssl/ssl_privkey.cc`)
  - `0x676e67/wreq` (`v0.16.5`, `main@67a4205e31`, PRs `#1273`, `#1356`, `#1362`, `#1371`, `#1373`, `#1441`, `#1443`, `#1446`, `#1449`, `#1460`)
  - `0x676e67/wreq-util` (`v0.2.1`, `main@5bfc992988`, PRs `#107`, `#114`, `#115`, `#120`, `#122`, `#130`, `#132`, `#136`)
  - `0x676e67/netty` (`0.2.5`, `main@c8f9c94a69`), `0x676e67/http2` (`0.5.20`, `master@ddb99c6db7`), `crates.io/api/v1/crates/{btls,btls-sys,tokio-btls,wreq,wreq-util,netty,http2,chromium-roots}`, `rust-lang/rust` (`1.100.1`)
- **Q2 (`x402` v2):**
  - `x402-foundation/x402` (`specs/x402-specification-v2.md`, `specs/transports-v2/http.md`, `specs/schemes/{exact,upto,batch-settlement,auth-capture}/`, `specs/extensions/payment_identifier.md`)
  - `x402-rs/x402-rs` (`crates.io` `x402-rs 0.12.5` & `x402-types`/`x402-chain-eip155`/`x402-chain-solana`/`x402-reqwest` `2.0.2`)
  - `qntx/r402` (`v0.22.0`, `crates/r402-{protocol,evm,svm,extensions,client,http}`, `deny.toml`, `LICENSE-MIT`, `LICENSE-APACHE`)
  - `solana-foundation/pay-kit` (`solana-pay-kit` `0.2.0` on crates.io / `0.10.0` in Git), `bitrouter/x402-kit` (`2.5.0`)
- **Q3 (`challenges.goodfetch.dev` & Rung 2 services):**
  - `bunkerity/bunkerweb` (`v1.6.19`, `docs/quickstart-guide.md`, `docs/integrations.md`, `docs/advanced.md`, `src/linux/*.service`)
  - `tiagozip/cap` (`capd@4.0.23`, `capd/Dockerfile`, `capd/package.json`, `LICENSE`), `TecharoHQ/anubis` (`v1.28.2`, `v1.29.0-pre1`), `git.gammaspectra.live/git/go-away` (`v0.7.0`), `corazawaf/coraza-caddy`, `sjtug/cerberus`, `JasonLovesDoggo/caddy-defender`, `crates.io/crates/iocaine` (`3.6.0`), `yunginnanet/HellPot`, `crowdsecurity/crowdsec` (`v1.8.3`, `config/crowdsec.service`, official CrowdSec system requirements & FAQ)
  - Oracle Cloud Infrastructure Always Free Resources (`https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm`), Google Cloud Always Free (`e2-micro`)
