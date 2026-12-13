[← Wiki Index](README.md) | [← Domain 01](01-standards-bot-auth-governance.md) | [Domain 03 →](03-browser-fingerprinting-consistency.md)

# Domain 02: Network, TCP, TLS/QUIC & HTTP/2–3 Fingerprinting

**Verification anchor:** `2026-12-13T14:27Z` (refreshed for Cloudflare `cf.tls_client_key_exchange_group` & `rustls 0.23.49`; deep-audited `2026-12-08 UTC`)
**Scope:** Passive and active L3/L4 (IP/TCP/UDP), L4–L6 latency geometry, L5/L6 (TLS 1.2/1.3, QUIC), and L7 (HTTP/1.1, HTTP/2, HTTP/3) client/server fingerprinting, network-wide fingerprint intelligence, protocol-impersonation stacks, JA4+ licensing and patent records, and architectural reassessment of the Goodfetch codebase.

---

## Executive Summary & Core Mental Model

**A network fingerprint describes the implementation that emitted a particular message, on a particular connection leg, in a particular state—not an abstract identity.** Before a single line of page JavaScript executes, an edge proxy or CDN (Cloudflare, Akamai, Fastly, AWS CloudFront, F5, DataDome edge integrations) observes five tightly coupled wire-level surfaces in sequence:

1. **L3/L4 IP & TCP SYN framing (`p0f` v3, `JA4T`, `JA4TS`):** Initial TTL or IPv6 Hop Limit, Don't Fragment (DF) bit, IPv4 Identification quirks, TCP receive window, exact TCP option kind ordering, MSS/MTU constraints, and window scale. These identify the OS kernel of the TCP-terminating leg and expose link-MTU clamping or middlebox termination.
2. **L4-to-L6 timing geometry (`JA4L`/`JA4LS`, TCP-to-TLS RTT delta):** Comparing the TCP handshake half-RTT against the first TLS/application handshake half-RTT detects split termination (SOCKS5, HTTP `CONNECT`, residential exit relays) because TCP terminates at the proxy hop while end-to-end TLS traverses back to the upstream client—subject to real-world jitter, mobile scheduling, and adversarial traffic-shaping limits.
3. **L5/L6 TLS 1.3 & QUIC `ClientHello` (`JA4`, `JA4_r`, QUIC Transport Parameters):** Cipher suites, sorted extensions, wire-ordered signature algorithms, GREASE placement, hybrid post-quantum key shares (`X25519MLKEM768` / `0x11ec`), post-quantum signature schemes (`ML-DSA` `0x0904`–`0x0906`), Encrypted Client Hello (`0xfe0d`), ALPS codepoints (`17513` vs. `17613`), Trust Anchor IDs (`0xca34`), experimental `server_padding` (`0x12e0`), and QUIC transport parameter values and ordering.
4. **L7 framing & header structure (Akamai HTTP/2, HTTP/3 `SETTINGS`/QPACK, `JA4H`):** Connection preface `SETTINGS` IDs/values/order, stream-0 `WINDOW_UPDATE` increment, RFC 9218 `Priority` vs. legacy RFC 7540 `PRIORITY` frames, pseudo-header order (`m,a,s,p` vs. `m,p,a,s` vs. `m,s,a,p`), HTTP/1.1 vs. HTTP/2/3 header ordering and casing, Fetch Metadata (`Sec-Fetch-*`), Client Hints (`Sec-CH-UA*` with deterministic GREASE brands), and scheme-gated `Accept-Encoding`.
5. **Global & temporal telemetry (Signals Intelligence, adaptive ML & session invariance):** Population-level hourly statistics keyed on JA4 (`h2h3_ratio_1h`, `browser_ratio_1h`, `heuristic_ratio_1h`, `cache_ratio_1h`, IP/UA/path diversity ranks), continuously retraining models (Cloudflare Adaptive Intelligence), and within-session invariance across cold and resumed handshakes.

```mermaid
flowchart LR
    C["Client / Browser / Proxy"] --> L34["L3/L4 IP & TCP SYN (p0f v3, JA4T, MTU/MSS, TTL)"]
    L34 --> L46["L4-L6 Timing Geometry (JA4L / JA4LS, TCP vs TLS RTT)"]
    L46 --> TLS["L5/L6 TLS 1.3 or QUIC ClientHello (JA4, PQ KeyShare, ML-DSA, ECH, TAI, QUIC TP)"]
    TLS --> H23["L7 HTTP/2 & HTTP/3 Framing (Akamai H2, QPACK/H3 SETTINGS, Pseudo-Headers)"]
    H23 --> HDR["L7 HTTP Headers & Semantics (JA4H, Sec-CH-UA, Sec-Fetch, Accept-Encoding)"]
    HDR --> INT["Edge Intelligence & Consistency Engine (Signals Intelligence, Adaptive ML, Session Checks)"]
```

Three analytical distinctions govern every interpretation in this chapter:
- **Offered, selected, and used are separate observations.** A client may offer `X25519MLKEM768` in `supported_groups` without sending its `key_share`, offer a `pre_shared_key` ticket (`0x0029`) that the server declines, or advertise `h2` ALPN and negotiate HTTP/1.1.
- **Connection, request, and population are separate units.** One TLS handshake can multiplex thousands of HTTP requests, whereas a CDN's JA4 Signals Intelligence metric aggregates millions of independent clients over an hour.
- **Equality depends on what the instrument retains.** Canonical `JA4` truncates hashes to 48 bits and omits `supported_groups`, `key_share` payloads, ALPS payloads, `trust_anchors` IDs, QUIC transport parameter values, and all L7 framing—so two clients with identical `JA4` strings can still be separated cleanly at TLS payload, QUIC, or HTTP/2 layers.

### Key Paradigm Shifts & Late-2025 to December 2026 Headlines

| Shift | Verified Technical & Operational Impact (as of 2026-12-08) |
|---|---|
| **Core TLS specs graduated from drafts to RFCs** | **RFC 9847** (IANA TLS/DTLS registry updates, Dec 2025), **RFC 9848** (ECH DNS bootstrap, Mar 2026), **RFC 9849** (Encrypted Client Hello `0xfe0d`, Mar 2026), **RFC 9846** (TLS 1.3bis superseding RFC 8446, Jul 2026), and **RFC 10024** (Hybrid ECDHE–ML-KEM groups `0x11eb`–`0x11ed`, obsoleting `0x6399`, Aug 2026). References still calling ECH or hybrid ML-KEM "drafts" are outdated. |
| **Chrome's 2026 ClientHello churn outpaced static impersonation stacks** | Between Chrome 151 and 159, Chromium sequentially introduced **ML-DSA** signature schemes (`0x0904`–`0x0906`, `draft-ietf-tls-mldsa-06`), **Trust Anchor Identifiers** (`0xca34` / `51764`, IANA temporary registration `2026-11-18`; draft `-08` `2026-12-02`), a **per-connection GREASE value at position 0 of `signature_algorithms`** (Chrome 152+), `image/jxl` in `Accept` (Chrome 155+), and field-trial-gated BoringSSL **`TLSEXT_TYPE_server_padding` (`0x12e0` / `4832`)** (Chrome 156+). |
| **December browser versions require platform & rollout-cohort precision** | On `2026-12-08`, Firefox Stable shipped **`162.0`** (ESR `153.9.0esr`). Google's feeds diverged by platform during the Chrome 159 rollout: Windows `win64` Stable reached **`159.0.8154.59`** (following `.58`), while Linux Stable and Chrome for Testing (`12:18:37 UTC`) remained **`158.0.8127.107`**. |
| **Key exchange, TLS auth & CA trust policies moved on separate tracks** | `X25519MLKEM768` (`0x11ec`) is now default across Chrome, Firefox, Safari (iOS/macOS 26+ TCP TLS), Go `1.24+` (`1.27.4` current), `rustls` (`0.23.48` with `aws-lc-rs`), and OpenSSL (`3.5+`/`4.x`, `4.1.1` current)—so `0x11ec` alone no longer separates browsers from programmatic clients. Separately, on **2026-12-03**, Google announced a **planned March 15, 2027** (Chrome 164+) distrust of ECDSA P-256 **CA keys**, and Mozilla reported >52% `X25519MLKEM768` handshake coverage, planned promotion of P-384 as classical fallback, and PQ TLS authentication landing for private PKIs. |
| **Cloudflare retired fixed ML model numbering** | After **v8** (June 2024 residential-proxy ML) and **v9** (final fixed model), Cloudflare launched **Adaptive Intelligence** on **2026-08-31** for auto-updating Enterprise zones—continuous retraining, shadow-mode validation, and short-lived disposable rules. Fixed "v8+" threshold descriptions no longer characterize current Cloudflare enforcement. |
| **OSS impersonation surged—with `wreq`/`btls` awaiting release packaging** | `apify/impit` `js-0.14.10` (`2026-12-08`) reached `chrome_157`/`firefox_158` and fixed HTTP/2 `SETTINGS` parity (with a process-wide env-var caveat). `lexiforest/curl-impersonate` `v2.4.2` (`2026-12-07`) reached `chrome154`/`firefox160`/`safari270` with raw QUIC transport parameters. `bogdanfinn/tls-client` `v1.18.1` (`2026-11-11`) added `chrome_154` + `safari_27_2`. Published `btls` `v0.5.6` and `wreq-util` `v0.2.1` (`Chrome149`) lag severely, **but both `btls@main` (BoringSSL `427ec40c`, 2026-09-29) and `wreq-util@main` (`Chrome157` + ML-DSA + `0xca34`) already have the code landed pending release**. |
| **FoxIO consolidated collectors & published a European patent filing** | On **2026-11-17** (commit `a9fcfd21`), FoxIO removed the Python and Rust reference implementations from `FoxIO-LLC/ja4` `main`, leaving `wireshark/source/packet-ja4.c` and `zeek/` active. Licensing remains strictly split: **JA4** (TLS client) is **BSD-3-Clause** with a non-patent pledge; all other **JA4+** methods remain under **FoxIO License 1.1**, backed by primary EPO application **EP 4 721 364 A1** (published `2026-04-08`, `PCT/US2024/031319`, `WO 2024/243601`). |

---

## 1. Taxonomy, Observation Points & Intermediary Boundaries

Network and transport fingerprinting is bounded by **where the sensor sits** and **which connection leg it terminates**. The IETF defines protocol wire semantics and IANA maintains codepoint registries; **`p0f`, `JA3`, `JA4+`, `JARM`, and Akamai's HTTP/2 format are fingerprinting conventions** whose cross-collector equivalence depends on implementation fidelity.

### 1.1 Observation Points & Principal Visibility Limits

| Observation Point | Directly Observable Signals | Principal Limits & Blind Spots | Governing Standards |
|---|---|---|---|
| **Passive packet sensor on a TCP leg** | IP version, received TTL / Hop Limit, DF/IP-ID quirks, TCP SYN/SYN-ACK window, scale, MSS, ordered options, packet timing, TLS record headers, plaintext `ClientHello` / `ServerHello` | Received TTL and timing depend on sensor vantage point; TLS 1.3 encrypts everything after `ServerHello` (including server ALPN in `EncryptedExtensions`); ECH hides `ClientHelloInner` | RFC 791, RFC 8200, RFC 6864, RFC 7323, RFC 9293, RFC 9846, RFC 9849 |
| **Passive packet sensor on a QUIC leg** | UDP packet sizes/timing, long-header version, visible Connection IDs, Retry/Version Negotiation, recoverable Initial `CRYPTO` frames for known versions (RFC 9001 Initial salt) | Handshake and 1-RTT application data use derived secrets; passive Initial decryption yields TLS `ClientHello` + client `quic_transport_parameters`, **not** server transport parameters or HTTP/3 `SETTINGS`/headers | RFC 9000, RFC 9001, RFC 9312, RFC 9368, RFC 9369 |
| **Terminating TLS / QUIC endpoint** | Selected TLS parameters, PSK acceptance/rejection, decrypted HTTP/1.1, HTTP/2, or HTTP/3 frames (`SETTINGS`, `WINDOW_UPDATE`, QPACK, pseudo-headers, raw header order/casing), local leg transport state | Any upstream CDN, reverse proxy, inspection appliance, or `CONNECT` proxy introduces an earlier leg whose TCP/TLS state the origin cannot observe directly | RFC 9110, RFC 9112, RFC 9113, RFC 9114, RFC 9204, RFC 9218 |
| **Application framework (post-HTTP decoding)** | Method, target URI, normalized header map, cookies, application behavior | Frameworks commonly lowercase, reorder, merge, or strip headers and hide HPACK/QPACK table usage and HTTP/2 preface settings unless instrumented below the handler | RFC 9110, RFC 9113, RFC 9204 |
| **Active probe on an authorized endpoint** | Response variation to controlled inputs: `JA4TScan` SYN-ACK backoff/RST timing, `JARM` / `JA4Scan-TLS` / `JA4Scan-QUIC` server probes, HelloRetryRequest forcing, `Accept-CH`/`Critical-CH` retries, `Alt-Svc` H3 upgrades, `GOAWAY` reconnection tests | Conditional on probe inputs, network path, and server policy; active server classification and passive client classification answer distinct questions | Nmap OS detection, Salesforce JARM, RFC 8942, RFC 7838 |
| **Network-wide intelligence classifier** | Per-JA4 global distributions (protocol ratios, browser-UA shares, cacheability, IP/UA/path diversity), cross-zone behavioral baselines, continuous adaptive ML | Dependent on provider traffic mix, product coverage, and model iteration; an individual origin cannot reproduce CDN-wide quantiles from local logs alone | Cloudflare Signals Intelligence & Adaptive Intelligence, Akamai Bot Manager |

### 1.2 Architectural Boundary: What Survives Intermediaries?

```mermaid
sequenceDiagram
    participant B as Client / Browser
    participant P as Proxy / VPN / Relay
    participant E as Edge WAF / Origin

    Note over B,E: Case A: Routed L3 VPN Tunnel (WireGuard / GRE / IPsec)
    B->>E: End-to-end TCP SYN (Client OS JA4T, potentially reduced MSS/MTU)
    B->>E: End-to-end TLS ClientHello (Client JA4, single-hop timing geometry)

    Note over B,E: Case B: TCP Byte Tunnel (HTTP CONNECT / SOCKS5 / Residential Exit)
    B->>P: TCP Handshake (Client-to-Proxy Leg)
    P->>E: New TCP SYN (Proxy OS JA4T, Proxy TTL, short Proxy-to-Edge TCP RTT)
    B-->>E: Tunneled TLS ClientHello (Client JA4, elevated TLS RTT vs TCP RTT)
    B-->>E: Tunneled HTTP/2 & Headers (Client Akamai H2 + JA4H)

    Note over B,E: Case C: TLS-Terminating Byte-Forwarding Relay (Goodfetch ADR 0124)
    B->>P: Browser TCP + TLS ClientHello
    P->>E: Relay TCP (Relay Host JA4T) + Mirrored TLS ClientHello (btls)
    P-->>E: Decrypted Browser HTTP/2 Bytes Forwarded Verbatim

    Note over B,E: Case D: Terminating CDN / HTTP Application Proxy
    B->>P: Browser TCP/QUIC + TLS + HTTP/2 or HTTP/3
    P->>E: Independent Edge-to-Origin TCP + TLS + Re-encoded HTTP/2 or HTTP/1.1
```

| Path Observed by Receiving Endpoint | L3/L4 Producer | L5/L6 TLS Producer | L7 HTTP Producer & Observable Consequences |
|---|---|---|---|
| **Direct browser** | Client kernel (TCP) / browser QUIC stack (UDP) | Browser / platform TLS | Browser owns framing, `SETTINGS`, pseudo-headers, compression, and headers end-to-end. |
| **Routed L3 VPN tunnel** | Client kernel (subject to tunnel MTU clamping & apparent exit IP) | Browser (end-to-end) | Browser L5–L7 semantics survive; MSS/MTU constraint, apparent geo/ASN, and base RTT shift. |
| **HTTP `CONNECT` / SOCKS5 byte tunnel** | **Proxy host OS kernel** | Browser (end-to-end) | Browser TLS and HTTP/2 survive verbatim, but **proxy OS `JA4T`/TTL** and **TCP-to-TLS RTT separation** become observable. |
| **TLS-terminating HTTP/2 byte-forwarding relay** | Relay host OS kernel | **Relay TLS library (`btls`)** | Browser HTTP/2 frames survive verbatim once ALPN matches, while TLS fidelity depends strictly on the relay's crypto stack. Does **not** transfer to HTTP/3 (QUIC binds streams to transport state). |
| **Terminating CDN / HTTP application proxy** | Edge-to-origin stack | Edge-to-origin stack | Connection pooling, header normalization, and H3-to-H2 or H2-to-H1 translation replace the original client signals completely. |

---

## 2. Deep Technical Mechanics

### 2.1 L3/L4 IP, TCP, Encapsulation Constraints & Latency Geometry

#### `p0f` v3 Passive OS & Link Fingerprinting

`p0f` v3 ([`p0f/docs/README`](https://github.com/p0f/p0f/blob/master/docs/README)) classifies hosts passively from TCP `SYN` and `SYN+ACK` headers using an eight-field colon-delimited grammar:

```text
ver : ittl : olen : mss : wsize,scale : olayout : quirks : pclass
```

- **`ver`**: IP version (`4` or `6`).
- **`ittl`**: *Estimated* initial TTL (`64` Linux/macOS/iOS/Android/FreeBSD, `128` Windows, `255` Solaris/network appliances). Only the **received** TTL (or IPv6 Hop Limit) is measured directly; initial TTL and intervening hop count (`ittl - received_ttl`) are inferred.
- **`olen`**: IP header option length in bytes (`0` on ordinary traffic).
- **`mss`**: Advertised TCP Maximum Segment Size (Option Kind `2`).
- **`wsize,scale`**: Advertised 16-bit TCP receive window (exact value, `mss*N`, or `mtu*N`) and Window Scale shift count (Option Kind `3`, [RFC 7323](https://www.rfc-editor.org/rfc/rfc7323)). Because window scaling takes effect only *after* the `SYN`/`SYN-ACK` exchange, multiplying the `SYN` window by $2^{\text{scale}}$ misrepresents the wire value.
- **`olayout`**: Exact wire-ordered comma-separated TCP options (`mss`, `nop`, `ws`, `sok` [SACK Permitted], `ts` [Timestamps], `eol+N`).
- **`quirks`**: Stack artifacts including `df` (Don't Fragment), `id+`/`id-` (non-zero IPv4 Identification when `DF=1`, noting [RFC 6864](https://www.rfc-editor.org/rfc/rfc6864) limits IPv4 ID meaning on atomic datagrams), `ecn`, `seq-`, `ack+`, `ts1-`, `ts2+`.
- **`pclass`**: `0` (no `SYN` payload) or `+` (payload present, e.g., TCP Fast Open).

#### `JA4T`, `JA4TS`, and `JA4TScan`

Verified from FoxIO's active reference Wireshark dissector ([`wireshark/source/packet-ja4.c`](https://github.com/FoxIO-LLC/ja4/blob/main/wireshark/source/packet-ja4.c)) and [JA4T design note (2024-04-23)](https://foxio.io/blog/ja4t-tcp-fingerprinting):

```text
JA4T  = <WindowSize>_<TCP_Options_Kind_Order>_<MSS>_<WindowScale>
JA4TS = <WindowSize>_<TCP_Options_Kind_Order>_<MSS>_<WindowScale>[_<retrans_s1>-<retrans_s2>...[-R<rst_s>]]
```

- **`WindowSize`**: Raw 16-bit TCP `SYN` (or `SYN-ACK`) window value (e.g., `64240`, `65535`).
- **`TCP_Options_Kind_Order`**: Hyphen-delimited decimal IANA TCP option kinds in exact arrival order (`2`=MSS, `1`=NOP, `3`=Window Scale, `4`=SACK Permitted, `8`=Timestamps, `0`=EOL), or `00` if absent.
- **`MSS` & `WindowScale`**: Decimal values (`00` when absent/zero; MSS zero-padded to two digits if `< 10`).
- **Retransmission & RST tail (`JA4TS` / active `JA4TScan`):** When a server retransmits `SYN-ACK` (because the client withheld `ACK`), FoxIO appends rounded inter-retransmission intervals in seconds (`_<t1>-<t2>...`) plus `-R<t>` if terminated by `RST`. Exponential backoff schedules sharply separate Linux, Windows, macOS/FreeBSD, and load balancers. Note that `JA4TS` is conditioned by the client's `SYN` offer (e.g., SACK/Timestamps appear only if offered).

Representative verified signatures from [`FoxIO-LLC/ja4/ja4plus-mapping.csv`](https://github.com/FoxIO-LLC/ja4/blob/main/ja4plus-mapping.csv):
- **Windows 10/11 (Ethernet):** `64240_2-1-3-1-1-4_1460_8` (no Timestamps `8` by default; `NOP` padding; `wscale=8`)
- **Linux / Ubuntu 22.04:** `65535_2-4-8-1-3_1460_8` or `64240_2-4-8-1-3_1460_7` (SACK `4` and Timestamps `8` before Window Scale `3`)
- **AWS EC2 Linux (VPC Jumbo frames):** `62727_2-4-8-1-3_8961_7` (MSS `8961` from AWS 9,001-byte VPC MTU)
- **macOS / iOS (XNU):** `65535_2-1-3-1-1-8-4-0-0_1460_6` (trailing EOL `0-0` padding, Timestamps `8` before SACK `4`, `wscale=6`)

#### MSS/MTU Clamping: Encapsulation Constraints (Not Unique Protocol Proofs)

Per [RFC 6691](https://www.rfc-editor.org/rfc/rfc6691), advertised TCP MSS bounds payload size to $\text{Link MTU} - \text{Fixed IP Header} - \text{Fixed TCP Header}$ (40 bytes for IPv4; 60 bytes for IPv6). Encapsulation overhead reduces available MSS predictably:
- **Standard Ethernet:** IPv4 MTU 1,500 -> **MSS 1460**; IPv6 -> **MSS 1440**.
- **PPPoE (DSL/Fiber):** 8-byte PPPoE/PPP header -> MTU 1,492 -> **MSS 1452**.
- **GRE ([RFC 2784](https://www.rfc-editor.org/rfc/rfc2784)) / IPIP:** 24-byte outer header -> MTU 1,476 -> **MSS 1436**.
- **WireGuard ([WireGuard protocol](https://www.wireguard.com/protocol/)):** 60-byte IPv4 or 80-byte IPv6 outer UDP/Noise overhead -> default MTU 1,420 -> **MSS 1380** (IPv4 inner) or **1360** (IPv6 inner); commercial VPNs (NordLynx, Surfshark WireGuard) frequently clamp to `1380`/`1360` while preserving client OS option ordering ([FoxIO VPN JA4T study](https://foxio.io/blog/investigating-surfshark-and-nordvpn-with-ja4t)).
- **Cloud overlays:** VXLAN (50-byte overhead) -> MTU 1,450 -> **MSS 1410**; AWS VPC jumbo MTU 9,001 -> **MSS 8961**.

**Critical qualification:** A reduced MSS is a **non-unique link-MTU constraint**, never standalone proof of a specific tunnel or VPN vendor. Cellular links, corporate IPSec gateways, ISP middleboxes, administrator MSS clamping, and IPv6 header differences can all produce identical MSS values. Conversely, **OS-stack contradiction**—such as a Windows Chrome `Sec-CH-UA-Platform: "Windows"` paired with a Linux proxy `JA4T` (`2-4-8-1-3`, TTL ~64)—is a deterministic proxy/intermediary indicator.

#### `JA4L` / `JA4LS` Latency Fingerprinting & Collector Unification

`JA4L` (client-to-observer latency) and `JA4LS` (server-to-observer latency) pair physical fiber-propagation bounds (~200,000 km/s in silica fiber, or ~5 μs/km one-way) with L4-vs.-L6 handshake timing to detect split TCP/TLS termination.

In FoxIO's active reference Wireshark dissector ([`packet-ja4.c:1341-1482`](https://github.com/FoxIO-LLC/ja4/blob/main/wireshark/source/packet-ja4.c), updated `2026-11-23` commit `dccfdd6e` for IPv6 Hop Limit and `2026-11-25` [PR `#343`](https://github.com/FoxIO-LLC/ja4/pull/343) for latency/memory-leak fixes), six timestamps observed at a single vantage point define the calculation:
- $A$: Client `SYN`
- $B$: Server `SYN-ACK`
- $C$: Client bare `ACK` (`seq=1, ack=1, tcp.len=0`)
- $D$: First client application payload (e.g., TLS `ClientHello`)
- $E$: First server application payload (e.g., TLS `ServerHello`)
- $F$: First client application payload after $E$ (e.g., TLS `Finished` / `ChangeCipherSpec`)

$$\text{JA4L} = \left\lfloor \frac{(C - B)_{\mu s}}{2} \right\rfloor \_ \text{TTL}_{\text{client}} \_ \left\lfloor \frac{(F - E)_{\mu s}}{2} \right\rfloor, \qquad \text{JA4L\_delta} = \text{round}_{0.1}\!\left(\frac{F - E}{C - B}\right)$$

For plaintext TCP without an application handshake exchange, the third token is literal `tcp`; for QUIC, Client/Server Initial and Handshake packets yield `<half_us>_<ttl>_quic`. On a direct connection, both TCP and TLS traverse the same path so $\text{JA4L\_delta} \approx 1.0\text{–}1.5$; through a remote TCP-terminating proxy where the exit sits near the edge, $(C - B)$ measures only the short edge-to-exit hop while $(F - E)$ includes the round trip back to the scraping client, producing large ratios (e.g., $10\times\text{–}20\times$).

**Collector schema caveat:** Earlier FoxIO Python/Rust prototypes emitted two-field `<half_us>_<ttl>` strings without the application-handshake delta, and on **2026-11-17** FoxIO merged commit `a9fcfd21` (*`fix(unification): remove rust and python implementation`*) deleting both from `main`. Any stored `JA4L` dataset must record collector name and revision alongside the string. Furthermore, asymmetric routing invalidates exact halving, server turnaround inflates $B - A$ near the origin, and propagation bounds cannot pinpoint a street address.

#### Empirical Limits of RTT-Based Proxy Detection & Cloudflare's ML Evolution

Academic and production evidence establishes both the utility and the fragility of latency-only heuristics:
- **USENIX Security 2024 (*CalcuLatency*, Ramesh et al.):** Across 210 direct measurements, only 3 exceeded a 50 ms cross-layer RTT difference, yielding a **0.95% false positive rate (2/210)** in controlled evaluation ([USENIX paper](https://www.usenix.org/system/files/usenixsecurity24-ramesh.pdf)). However, mobile radio wake-up, satellite broadband (Starlink/GEO), Performance Enhancing Proxies (PEPs), packet loss, and TLS compute latency all inflate raw RTT deltas on legitimate users.
- **NDSS 2026 (*Beyond RTT*):** Analyzing **15 months (900 GB) and >110,000 residential proxy connections** from Bright Data's EarnApp, researchers demonstrated that simple adversarial traffic-scheduling attacks collapse an earlier RTT-only detector's recall from **99% down to 8%**. Their proposed two-tiered flow-correlation and Transformer architecture (*CorrTransform*) explicitly separated ISP vantage points from content-provider visibility ([NDSS 2026 paper](https://www.ndss-symposium.org/wp-content/uploads/2026-f2086-paper.pdf)).
- **Cloudflare Bot Management (v8 -> v9 -> Adaptive Intelligence):** In June 2024, Cloudflare deployed **ML model v8** fusing latency-derived features with ASN/geo expectations, TLS/HTTP/2 fingerprints, and behavioral context—noting that roughly **4 of 5 requests** from residential-proxy IPs come from legitimate co-located household devices, making IP blocklisting unviable ([Cloudflare v8 blog (2024-06-24)](https://blog.cloudflare.com/residential-proxy-bot-detection-using-machine-learning/)). By September 2025, Cloudflare observed **11 billion requests in 7 days** from residential/commercial proxies and layered per-customer behavioral baselines on top ([Cloudflare blog (2025-09-23)](https://blog.cloudflare.com/per-customer-bot-defenses/)). On **2026-08-31**, Cloudflare designated **v9 as the final fixed numbered ML model** and launched **Adaptive Intelligence** for auto-updating Enterprise zones—continuously retraining on live telemetry, validating in shadow mode, and rotating short-lived disposable rules ([Cloudflare changelog (2026-08-31)](https://developers.cloudflare.com/changelog/post/2026-08-31-adaptive-intelligence/); [ML models reference](https://developers.cloudflare.com/bots/reference/machine-learning-models/)). Production feature weights and decision boundaries remain undisclosed.

---

### 2.2 TLS 1.2 / 1.3 Fingerprinting (`JA3` -> `JA4`), GREASE & 2025–2026 Extensions

#### Collapse of `JA3` and Rise of `JA4`

**JA3** ([Salesforce `ja3`](https://github.com/salesforce/ja3), 2017) took the MD5 hash of decimal `SSLVersion,Ciphers,Extensions,EllipticCurves,EllipticCurvePointFormats` in wire arrival order (filtering GREASE). Because **Chrome 106–110** rolled out randomized `ClientHello` extension permutation (`PermuteTLSExtensions`), dominant Chrome JA3 hashes collapsed in production starting **January 20, 2023** ([Fastly analysis (2023-02-08)](https://www.fastly.com/blog/a-first-look-at-chromes-tls-clienthello-permutation-in-the-wild)): permuting 16–18 extensions yields $16! \approx 2.1 \times 10^{13}$ distinct JA3 hashes per Chrome binary. **JA3S** (ServerHello) remains deterministic only conditionally on what the client offered and TLS 1.2 vs. 1.3 visibility.

**JA4** ([FoxIO `JA4.md`](https://github.com/FoxIO-LLC/ja4/blob/main/technical_details/JA4.md), introduced `2023-09-26`) solved permutation fragility, added protocol/SNI/ALPN metadata, incorporated ordered `signature_algorithms`, and made the prefix human-readable.

#### Exact `JA4` Construction (`JA4_a` _ `JA4_b` _ `JA4_c`)

Example: `t13d1517h2_8daaf6152771_cb7bf5808d99`

| Segment | Exact Wire Construction | Retained vs. Discarded Information |
|---|---|---|
| **`JA4_a`** (10 chars) | `<proto:1><ver:2><sni:1><ciphers:2><exts:2><alpn:2>`:<br>- `proto`: `t` (TLS/TCP), `q` (QUIC/UDP), `d` (DTLS).<br>- `ver`: Highest non-GREASE `supported_versions` (`0x002b`), else `ClientHello.legacy_version` (never outer record version): `13` (`0x0304`), `12` (`0x0303`), `11`, `10`, `s3`, `s2`, `d1`–`d3`, `00`.<br>- `sni`: `d` if `0x0000` present, else `i`.<br>- `ciphers`: 2-digit non-GREASE count (cap `99`), *including* SCSV (`0x00ff`, `0x5600`).<br>- `exts`: 2-digit non-GREASE count (cap `99`), **including** SNI (`0x0000`) and ALPN (`0x0010`).<br>- `alpn`: First & last chars of the **first** ALPN entry (`h2` -> `h2`, `http/1.1` -> `h1`, `h3` -> `h3`; single char doubled; absent/empty -> `00`). **Non-alphanumeric rule:** if either boundary byte is not ASCII alphanumeric (`0-9A-Za-z`), output the first and last hex nibbles of the raw bytes (e.g., `0xAB 0xCD` -> `ad`). | Readable without lookup. Records SNI *presence* (not hostname) and only the *first* offered ALPN token (not full list or server selection). |
| **`JA4_b`** (12 hex) | Remove GREASE from cipher suites, **sort ascending in lowercase 4-hex**, join with `,`, SHA-256, take first 12 lowercase hex chars (`000000000000` if empty). | Captures cipher-set membership; discards cipher preference order. 48-bit truncation. |
| **`JA4_c`** (12 hex) | Remove GREASE, SNI (`0000`), and ALPN (`0010`) from extension types; **sort ascending in lowercase 4-hex**, join with `,`. If `signature_algorithms` (`0x000d`) contains non-GREASE values, append `_` followed by those lowercase 4-hex codes **in original wire order (unsorted)**. SHA-256 first 12 hex chars (`000000000000` if extension list is empty). | Survives Chrome extension permutation while keeping `signature_algorithms` order. **Discards all extension payloads**: `supported_groups`, `key_share` choices, `compress_certificate` algorithms, ALPS values, `trust_anchors` IDs, and QUIC transport parameters. |

- **Variants:** `JA4_r` emits unhashed sorted lists for exact diffing; `JA4_o` / `JA4_ro` preserve **original wire order** (including `0000` and `0010`, minus GREASE), separating fixed-order stacks (Firefox, Safari, libraries) from permuting Chromium.
- **`JA4S` (ServerHello):** `<proto><ver><ext_cnt><alpn>_<cipher_4hex>_<sha12(exts_in_wire_order)>` ([`packet-ja4.c:588-601`](https://github.com/FoxIO-LLC/ja4/blob/main/wireshark/source/packet-ja4.c); non-alphanumeric ALPN handling fixed in FoxIO [PR `#344`](https://github.com/FoxIO-LLC/ja4/pull/344) on `2026-11-25`).

#### GREASE (RFC 8701) Filtering Pitfalls

[RFC 8701 §2](https://www.rfc-editor.org/rfc/rfc8701.html#section-2) reserves exactly **16** two-byte codepoints whose high and low bytes are equal and end in nibble `0xA` (`0x0a0a`, `0x1a1a`, ..., `0xfafa`). The exact predicate (verified in [`packet-ja4.c:32`](https://github.com/FoxIO-LLC/ja4/blob/main/wireshark/source/packet-ja4.c)) is:

```c
#define IS_GREASE_TLS(x) ((((x) & 0x0f0f) == 0x0a0a) && (((x) & 0xff) == (((x) >> 8) & 0xff)))
```

Three recurring parser bugs distort JA4 telemetry in practice:
1. **Omitting GREASE filtering on `signature_algorithms` (`0x000d`):** Starting in **Chrome 152+**, BoringSSL inserts a fresh per-connection GREASE value at index 0 of `signature_algorithms` (alongside ciphers, extensions, `supported_groups`, `supported_versions`, `key_share`, and `psk_key_exchange_modes`). Parsers that strip GREASE only from ciphers/extensions produce a different `JA4_c` on every Chrome connection—the exact defect Goodfetch's lab diagnosed on `2026-10-08`.
2. **Over-broad bitmasking (`(x & 0x0f0f) == 0x0a0a` without byte equality):** Falsely discards 240 non-GREASE values (`0x0a1a`, `0x1a2a`, etc.). Verified live in Section 6: Goodfetch's `egress_relay/client_hello.rs:423` uses the exact RFC 8701 check, whereas both `proving-ground/src/client_hello.rs:87` and `rnd/lab/fixtures/tls-fingerprint.ts:4` currently use the over-broad mask.
3. **Confusing ECH GREASE (`0xfe0d`) with RFC 8701 GREASE:** ECH GREASE uses the real standardized extension ID `65037` (`0xfe0d`) with a dummy HPKE payload and must **never** be stripped from JA4.

#### Connection State: Session Resumption (`0x0029`/`0x002a`) vs. `ja4_base`

Under [RFC 9846 §4.2.11](https://datatracker.ietf.org/doc/html/rfc9846), a client attempting TLS 1.3 resumption appends `pre_shared_key` (`41` / `0x0029`) as the mandatory final extension (and optionally `early_data` `42` / `0x002a` for 0-RTT), incrementing `JA4_a`'s extension count by +1/+2 and changing `JA4_c`. Production detectors and Goodfetch's Proving Ground therefore compute both raw `ja4` and a normalized **`ja4_base`** with `0x0029` and `0x002a` removed, while tracking resumption behavior separately—remembering that seeing `0x0029` in a `ClientHello` proves a **PSK offer**, whereas verifying actual resumption requires inspecting `ServerHello` or endpoint TLS state.

#### Critical 2025–2026 TLS Extensions & Post-Quantum Cryptography

1. **Hybrid Post-Quantum Key Exchange — `X25519MLKEM768` (`4588` / `0x11ec`, RFC 10024):**
   - Ratified in **[RFC 10024 (August 2026)](https://www.rfc-editor.org/rfc/rfc10024.json)** alongside `SecP256r1MLKEM768` (`4587` / `0x11eb`) and `SecP384r1MLKEM1024` (`4589` / `0x11ed`), formally obsoleting `X25519Kyber768Draft00` (`25497` / `0x6399`, IANA status `D`). Only `X25519MLKEM768` carries IANA `Recommended = Y` ([IANA Supported Groups CSV](https://www.iana.org/assignments/tls-parameters/tls-parameters-8.csv)). Pure ML-KEM groups (`MLKEM512`=512, `MLKEM768`=513, `MLKEM1024`=514, `draft-ietf-tls-mlkem-10`) are registered with `Recommended = N`.
   - **Exact wire layout & historical byte-order trap:** Verified directly in RFC 10024 §§4.1–4.2, the `X25519MLKEM768` client `key_exchange` is **1,216 bytes** consisting of **1,184 bytes of FIPS 203 ML-KEM-768 encapsulation key FIRST, followed by 32 bytes of X25519 share** (the opposite of its name, retained for historical compatibility; by contrast, `SecP256r1MLKEM768` puts `secp256r1` first). The server `key_exchange` is **1,120 bytes** (1,088-byte ML-KEM ciphertext + 32-byte X25519 share). The larger share expands `ClientHello` to ~1.5–1.8 KiB, frequently fragmenting across two TCP segments on 1,460-byte MSS paths.
   - **Universal Dec 2026 baseline:** Enabled by default in Chrome (131+), Firefox (133+; >52% of handshakes per Mozilla's Dec 3, 2026 report), Safari on iOS/iPadOS/macOS 26+ over TCP TLS ([Apple TLS Security](https://support.apple.com/guide/security/tls-security-sec100a75d12/web)), Go `crypto/tls` (1.24+; +2 hybrids in 1.26; current `go1.27.4`), `rustls` (`0.23.48` with `aws-lc-rs`), and OpenSSL (`3.5+`/`4.x`; current `4.1.1`). Presence of `0x11ec` is no longer a browser-exclusive signal; its **absence** in a client claiming modern Chrome/Firefox/Safari is a strong contradiction.

2. **Post-Quantum Signature Schemes — ML-DSA (`0x0904`–`0x0906`):**
   - Registered in IANA `SignatureScheme` ([IANA CSV](https://www.iana.org/assignments/tls-parameters/tls-signaturescheme.csv)) for [`draft-ietf-tls-mldsa-06`](https://datatracker.ietf.org/doc/draft-ietf-tls-mldsa/) (in RFC Editor queue as of `2026-11-24`, distinct from X.509 identifiers published in **[RFC 9881 (October 2025)](https://www.rfc-editor.org/rfc/rfc9881.json)**): `mldsa44` (`0x0904`), `mldsa65` (`0x0905`), `mldsa87` (`0x0906`).
   - **Fingerprinting impact:** Chrome 151+ prepends `0x0904, 0x0905, 0x0906` to `signature_algorithms` (preceded by per-connection GREASE from Chrome 152+). Because `JA4_c` hashes `signature_algorithms` in wire order, any stack built on pre-2026 BoringSSL (including Goodfetch's currently pinned `btls` `0.5.6`) emits a different `JA4_c` from Chrome 151–159.

3. **Encrypted Client Hello (`0xfe0d` / `65037`, RFC 9849 & RFC 9848):**
   - Published as **[RFC 9849 (March 2026)](https://www.rfc-editor.org/rfc/rfc9849.json)** with DNS `HTTPS`/`SVCB` bootstrapping in **[RFC 9848 (March 2026)](https://www.rfc-editor.org/rfc/rfc9848.json)**. A real ECH offer encrypts `ClientHelloInner` inside `ClientHelloOuter` using HPKE; when no DNS `ECHConfig` exists, Chrome and Firefox still emit **ECH GREASE** (`0xfe0d`, type `outer`, random HPKE payload). Always record whether an observed `JA4` describes an outer or decrypted inner hello. OpenSSL `4.1.1`/`4.0.4`/`3.5.10` (`2026-12-01`) patched an ECH HelloRetryRequest SNI verification flaw.

4. **ALPS (`application_settings`) Codepoint Migration (`17513` -> `17613`):**
   - Defined in expired individual draft [`draft-vvv-tls-alps-01`](https://datatracker.ietf.org/doc/draft-vvv-tls-alps/) (non-IANA, maintained in BoringSSL/QUICHE). To fix an `ACCEPT_CH` length-encoding flaw, Chromium migrated from `TLSEXT_TYPE_application_settings_old` (`17513` / `0x4469`) to `TLSEXT_TYPE_application_settings` (`17613` / `0x44cd`) starting in Chrome 133 ([BoringSSL `tls1.h`](https://raw.githubusercontent.com/google/boringssl/main/include/openssl/tls1.h); [QUICHE commit `bfc16b2a` (2025-09-10)](https://quiche.googlesource.com/quiche.git/+/bfc16b2a2a6a46c2823b48c12c4ec542f63d436d)). Emitting `17513` while claiming Chrome 133–159 changes `JA4_c` without changing extension count. Neither Firefox nor Safari sends ALPS.

5. **TLS Trust Anchor Identifiers (`0xca34` / `51764`):**
   - Temporarily registered in IANA on **2026-11-18** (expires `2027-11-18`, [IANA ExtensionType CSV](https://www.iana.org/assignments/tls-extensiontype-values/tls-extensiontype-values-1.csv)) under [`draft-ietf-tls-trust-anchor-ids`](https://datatracker.ietf.org/doc/draft-ietf-tls-trust-anchor-ids/) (revision `-08` posted `2026-12-02`).
   - Shipped by default in **Chrome 152+**, advertising **28 Trust Anchor IDs** (13 roots from the Chrome Root Store + 15 Chromium-shipped intermediates: Let's Encrypt E7–E9, R12–R14; Google WR1–WR4, WE1–WE4, AE1). Notably, **Chrome 152/153** emitted those IDs in per-context salted `flat_hash_set` order, whereas **Chrome 154+** deterministically sorts raw IDs before length-prefixing ([Chromium `net/cert/x509_util.cc`](https://chromium.googlesource.com/chromium/src/+/731082f0a26ce4b3976c3d82943092f5d13daf13/net/cert/x509_util.cc), verified via `wreq-util@main`).
   - **Impersonation trap:** Advertising Chromium's 15 intermediate IDs without bundling those intermediates in the client's verifier breaks TLS verification if a server elides those intermediates from its certificate chain—which is why `apify/impit` deliberately sends only the 13 Mozilla-present roots (preserving `JA4_c`, which ignores `0xca34` payload, while differing in wire payload size), whereas `curl-impersonate` and `wreq-util@main` (via `chromium-roots`) bundle the full set.

6. **Experimental `TLSEXT_TYPE_server_padding` (`0x12e0` / `4832`):**
   - Non-IANA BoringSSL extension added `2026-05-12` ([BoringSSL commit `3c6ffab1`](https://boringssl.googlesource.com/boringssl/+/3c6ffab1743dc0d1f1d43f91e6084be627ca1995%5E%21/); [`tls1.h`](https://raw.githubusercontent.com/google/boringssl/main/include/openssl/tls1.h)) allowing a TLS 1.3 client to request padding in the server's encrypted handshake. Activated in Chrome 156+ when Chromium's built-in field-trial configuration is enabled (absent with `--disable-field-trial-config`), directly explaining the `17`-vs.-`18` extension split in Goodfetch's Proving Ground fixtures.

7. **Browser-Differentiating Standard Extensions:**
   - `compress_certificate` (`27` / `0x001b`, [RFC 8879](https://www.rfc-editor.org/rfc/rfc8879.html)): Chrome sends `brotli` (`2`); Firefox 133+ sends `zlib, brotli, zstd` (`1, 2, 3`); Safari sends `zlib` (`1`) in observed captures. (Operates on TLS certificates only, independent of HTTP `Accept-Encoding`.)
   - `delegated_credential` (`34` / `0x0022`, [RFC 9345](https://www.rfc-editor.org/rfc/rfc9345.html)) and `record_size_limit` (`28` / `0x001c`, [RFC 8449](https://www.rfc-editor.org/rfc/rfc8449.html), value `16385` / `0x4001`): Sent by **Firefox**; omitted by Chrome and Safari.
   - `status_request` (`5`, [RFC 6066](https://www.rfc-editor.org/rfc/rfc6066)) & `signed_certificate_timestamp` (`18`, legacy CT v1; CT v2 is [RFC 9162](https://www.rfc-editor.org/rfc/rfc9162)): Offered by Chrome, Safari, and Firefox 135+ (absent in older Firefox 128–133).

---

### 2.3 QUIC & HTTP/3 Fingerprinting

QUIC ([RFC 9000](https://www.rfc-editor.org/rfc/rfc9000.html), [RFC 9001](https://www.rfc-editor.org/rfc/rfc9001.html)) embeds TLS 1.3 handshake messages inside UDP `CRYPTO` frames rather than TLS records. Because Initial packet protection derives keys from a version-specific public salt and the client's Destination Connection ID, passive observers that capture the Initial packets can reassemble the TLS `ClientHello` and client `quic_transport_parameters` (`57` / `0x0039`), subject to packet loss, Retry, or mid-connection capture. Server transport parameters and HTTP/3 control frames remain encrypted under Handshake/1-RTT keys and require endpoint visibility or authorized decryption.

#### `JA4` QUIC (`q` Prefix)

`JA4` marks QUIC `ClientHello` frames with prefix `q` (e.g., Chromium `q13d0312h3_55b375c5d22e_06cda9e17597`):
- **Cipher count drops to `03`** (only TLS 1.3 AEAD suites `0x1301`–`0x1303`; TLS 1.2 suites are invalid in QUIC per RFC 9001 §4.2).
- **ALPN becomes `h3`**.
- **Extension `57` (`0x0039`, `quic_transport_parameters`)** replaces TCP-only extensions (`renegotiation_info` `0xff01`, `extended_master_secret` `0x0017`, `ec_point_formats` `0x000b`, `session_ticket` `0x0023`).
- `JA4` records only the *presence* of extension `57`, discarding QUIC version, parameter values, and parameter ordering.

#### QUIC Transport Parameters, Versions & HTTP/3 `SETTINGS`

Extension `57` encodes variable-length-integer `(id, length, value)` tuples ([IANA QUIC Registry](https://www.iana.org/assignments/quic/quic.xhtml)). Although RFC 9000 §18 assigns no preference semantics to parameter order, serializers emit deterministic layouts—and explicit presence must be tracked separately from omitted RFC defaults:

| QUIC / H3 Parameter (ID) | Chrome 154+ (Google QUICHE, captured in `curl-impersonate v2.4.2`) | Firefox (Mozilla Neqo, secondary where noted) | Safari 27.0 (Apple `Network.framework`, captured in `curl-impersonate v2.4.2`) |
|---|---|---|---|
| `max_idle_timeout` (`0x01`) | `30000` (30 s) | `30000` | `300000` (300 s) |
| `max_udp_payload_size` (`0x03`) | `1472` | `1472` / default | omitted (RFC default `65527`) |
| `initial_max_data` (`0x04`) | `15728640` (15 MiB) | `25165824` (24 MiB) *(secondary)* | `16777216` (16 MiB) |
| `initial_max_stream_data_bidi_local` (`0x05`) | `6291456` (6 MiB) | Distinct Neqo window | `2097152` (2 MiB) |
| `initial_max_stream_data_bidi_remote` (`0x06`) | `6291456` | Distinct Neqo window | `2097152` |
| `initial_max_stream_data_uni` (`0x07`) | `6291456` | Distinct Neqo window | `2097152` |
| `initial_max_streams_bidi` (`0x08`) | `100` | `16` *(secondary)* | omitted / dynamic |
| `initial_max_streams_uni` (`0x09`) | `103` | Distinct Neqo limit | `8` |
| `active_connection_id_limit` (`0x0e`) | omitted (RFC default `2`) | Set | `64` |
| `version_information` (`0x11`, RFC 9368) | `1, [GREASE, 1]` | RFC 9369 v2/v1 | omitted |
| `max_datagram_frame_size` (`0x20`, RFC 9221) | `65536` | `0` / conditional | omitted |
| **GREASE TP** (`31*N + 27`, RFC 9000 §18.1) | **Yes** | **Yes** | Absent in `safari270` capture |
| **Proprietary TP** | **`0x3128` (`12584`) = `"ORIG"` (`0x4f524947`)** (`google_connection_options`) | None | None |
| **HTTP/3 `SETTINGS`** (RFC 9114/9204) | `1:65536;6:262144;7:100;51:1;GREASE` (`0x33` H3 datagram) | Neqo QPACK + H3 GREASE | `1:16383;7:100;GREASE` |

Additional QUIC/H3 fingerprinting dimensions include **QPACK dynamic table behavior** ([RFC 9204](https://www.rfc-editor.org/rfc/rfc9204.html): advertised `SETTINGS_QPACK_MAX_TABLE_CAPACITY=0x01` and `SETTINGS_QPACK_BLOCKED_STREAMS=0x07` default to `0`, distinct from actual encoder insertions), **HTTP/3 GREASE settings** (`0x1f*N + 0x21`, RFC 9114 §7.2.4.1), **spin bit** behavior (RFC 9000 §17.4, legitimately disabled/randomized by privacy-focused stacks), **QUIC v1/v2 Version Negotiation** ([RFC 9368](https://www.rfc-editor.org/rfc/rfc9368), [RFC 9369](https://datatracker.ietf.org/doc/rfc9369/)), and **Initial datagram padding / Connection ID lengths**.

On the server side, the **ACM IMC 2026** longitudinal study (*A QUIC Look Back*, Kempf et al., weekly scans April 2021–February 2026) fingerprinted **22 distinct QUIC server libraries** and documented a persistent long tail of outdated drafts and default transport parameters ([TUM publication (2026-10-12)](https://portal.fis.tum.de/en/publications/a-quic-look-back-longitudinal-internet-scale-deployment-and-trans/)). On the client side, actual HTTP/3 adoption is shaped by DNS `HTTPS` service bindings ([RFC 9460](https://www.rfc-editor.org/rfc/rfc9460)), `Alt-Svc` caching ([RFC 7838](https://www.rfc-editor.org/rfc/rfc7838)), UDP/443 firewall policy, and proxy capabilities—so absent HTTP/3 on a single connection is non-conclusive, whereas generic programmatic H3 clients emitting minimal 2-setting maps in random order are immediately distinct.

---

### 2.4 HTTP/2, HTTP/1.1 & Request Metadata Fingerprinting

#### Akamai HTTP/2 Passive Fingerprinting

Defined by Shuster at Black Hat Europe 2017 ([Akamai white paper](https://www.blackhat.com/docs/eu-17/materials/eu-17-Shuster-Passive-Fingerprinting-Of-HTTP2-Clients-wp.pdf)), the four-part pipe-delimited preface signature captures:

```text
<SETTINGS id:val;...> | <WINDOW_UPDATE_increment_or_00> | <PRIORITY_tuples_or_0> | <Pseudo_Header_Order>
```

1. **Initial `SETTINGS` frame ([RFC 9113 §6.5](https://www.rfc-editor.org/rfc/rfc9113.html)):** Each entry is a 16-bit ID + 32-bit value ([IANA HTTP/2 Parameters](https://www.iana.org/assignments/http2-parameters/http2-parameters.xhtml)):
   - `1` (`HEADER_TABLE_SIZE`, HPACK decoder capacity; [RFC 7541](https://www.rfc-editor.org/rfc/rfc7541.html) default is **4,096**, Chrome/Firefox advertise **65,536**, Safari omits -> 4,096).
   - `2` (`ENABLE_PUSH`: `0` in Chrome, Firefox 135+, Safari; omitted in Firefox 128).
   - `3` (`MAX_CONCURRENT_STREAMS`: `100` in Safari; omitted in modern Chrome/Firefox).
   - `4` (`INITIAL_WINDOW_SIZE`, per-stream window: `6291456` Chrome, `131072` Firefox, `2097152` Safari 26/27 capture).
   - `5` (`MAX_FRAME_SIZE`: `16384` in Firefox; **omitted** in Chrome 116–159 and Safari).
   - `6` (`MAX_HEADER_LIST_SIZE`: `262144` in Chrome; **omitted** in Firefox 128–160 and Safari).
   - `8` (`ENABLE_CONNECT_PROTOCOL`, RFC 8441).
   - `9` (`SETTINGS_NO_RFC7540_PRIORITIES`, **[RFC 9218](https://www.rfc-editor.org/rfc/rfc9218.html)**): Sent as `9:1` by Safari 18/26/27 and Firefox 128.
2. **Stream-0 `WINDOW_UPDATE` increment (RFC 9113 §6.9):** The initial connection flow-control window is 65,535 bytes; `WINDOW_UPDATE` carries the 31-bit **increment** (or `00` if absent)—confusing the increment with the resulting total window is a common collector bug:
   - **Chrome:** `15663105` (total 15 MiB = `15,728,640`)
   - **Firefox:** `12517377` (total 12 MiB = `12,582,912`)
   - **Safari 26–27 capture:** `10420225` (total 10 MiB = `10,485,760`)
3. **Priorities (`PRIORITY` frames vs. RFC 9218):** RFC 9113 formally deprecated RFC 7540 priority trees (`stream-ID:exclusive:dependency:weight`, coded `0` when absent). Modern browsers instead emit **`priority: u=0, i`** (urgency 0, incremental; RFC 9218 defaults are `u=3`, incremental `false`) over HTTP/2 and HTTP/3 (omitted over HTTP/1.1). A passive recorder capturing only Akamai's legacy third field misses RFC 9218 signaling.
4. **Pseudo-header order (with explicit provenance):**
   - **Chromium / Chrome:** `:method, :authority, :scheme, :path` -> **`m,a,s,p`** (verified in release-tagged [`chromium/158.0.8127.107/net/spdy/spdy_http_utils.cc`](https://raw.githubusercontent.com/chromium/chromium/158.0.8127.107/net/spdy/spdy_http_utils.cc)).
   - **Firefox:** `:method, :path, :authority, :scheme` -> **`m,p,a,s`** (verified in release-tagged [`firefox/FIREFOX_162_0_RELEASE/netwerk/protocol/http/Http2Compression.cpp`](https://raw.githubusercontent.com/mozilla-firefox/firefox/FIREFOX_162_0_RELEASE/netwerk/protocol/http/Http2Compression.cpp)).
   - **Safari:** Akamai's 2017 white paper measured **Safari 10.1** (and captures through Safari 17) as `:method, :scheme, :path, :authority` (`m,s,p,a`). Third-party wire captures in `lexiforest/curl-impersonate` `v2.4.2` (`safari270`) record **Safari 18.4 / 26 / 27** shifting to `:method, :scheme, :authority, :path` (**`m,s,a,p`**); because Apple's `Network.framework` is closed source, this post-2024 shift is attested by wire captures rather than first-party source.

Representative Akamai HTTP/2 fingerprints (Dec 2026):
- **Chrome 151–159:** `1:65536;2:0;4:6291456;6:262144|15663105|0|m,a,s,p`
- **Firefox 135–160:** `1:65536;2:0;4:131072;5:16384|12517377|0|m,p,a,s`
- **Safari 26–27 *(third-party capture)*:** `2:0;3:100;4:2097152;9:1|10420225|0|m,s,a,p`

#### `JA4H` (Per-Request HTTP Client Fingerprint)

Verified from [`packet-ja4.c`](https://github.com/FoxIO-LLC/ja4/blob/main/wireshark/source/packet-ja4.c) and [`JA4H.md`](https://github.com/FoxIO-LLC/ja4/blob/main/technical_details/JA4H.md):

```text
JA4H = <method2><ver2><cookie:c|n><referer:r|n><hdr_cnt2><lang4>_<sha12(headers_in_order)>_<sha12(sorted_cookie_names)>_<sha12(sorted_cookie_pairs)>
```

- **`JA4H_a`**: Lowercase 2-letter method (`ge`, `po`, `he`, `pu`, `de`, `op`, `pa`, `00`), HTTP version (`10`, `11`, `20`, `30`), `Cookie` (`c`/`n`) and `Referer` (`r`/`n`) presence, 2-digit eligible header count (excluding `Cookie`, `Referer`, and HTTP/2 pseudo-headers; cap `99`), and first 4 lowercase letters of primary `Accept-Language` (hyphens/spaces stripped, non-alpha hex-encoded, zero-padded, e.g., `en-US` -> `enus`; absent -> `0000`).
- **`JA4H_b`**: 12-hex SHA-256 of comma-delimited header names in **exact wire arrival order and original casing** (excluding `Cookie`, `Referer`, and HTTP/2 pseudo-headers).
- **`JA4H_c` / `JA4H_d`**: 12-hex SHA-256 of sorted cookie names (`c`) and sorted `name=value` pairs (`d`), or `000000000000` when absent. Because `JA4H_d` hashes session-identifying cookie values, it is linkable metadata requiring strict retention/access controls.
- **Collector equivalence warning:** Until [FoxIO PR `#309` (`2026-08-27`)](https://github.com/FoxIO-LLC/ja4/pull/309), FoxIO's own Rust collector erroneously included HTTP/2 pseudo-headers in the `JA4H` header count and hash—illustrating why collectors must be audited against the wire specification before comparing outputs across vendors.

#### Header Ordering, Content Negotiation, Fetch Metadata & Client Hints

Akamai's Bot Manager ("Transparent Detection") explicitly documents flagging *"out-of-order headers and browser version mismatches"* ([Akamai TechDocs](https://techdocs.akamai.com/cloud-security/docs/detection-methods); production rule weights remain undisclosed):

1. **Header Ordering & Protocol Casing:** HTTP/2 and HTTP/3 require lowercase header names and forbid hop-by-hop `Connection` headers (only `te: trailers` is permitted, RFC 9113 §8.2.2), whereas HTTP/1.1 preserves Title-Case. Representative HTTP/2 top-level document navigation header orders:
   - **Chrome 155–159:** `sec-ch-ua`, `sec-ch-ua-mobile`, `sec-ch-ua-platform`, `upgrade-insecure-requests`, `user-agent`, `accept`, `sec-fetch-site`, `sec-fetch-mode`, `sec-fetch-user`, `sec-fetch-dest`, `accept-encoding`, `accept-language`, `priority` (with `referer`/`cookie` in fixed slots).
   - **Firefox 158–162:** `user-agent`, `accept`, `accept-language`, `accept-encoding`, `upgrade-insecure-requests`, `sec-fetch-dest`, `sec-fetch-mode`, `sec-fetch-site`, `sec-fetch-user`, `priority`, `te: trailers` (uniquely emits `te: trailers`; never emits `sec-ch-ua*`).
   - **Safari 26–27 *(third-party capture)*:** `sec-fetch-dest`, `user-agent`, `accept`, `sec-fetch-site`, `sec-fetch-mode`, `accept-language`, `priority`, `accept-encoding` (`sec-fetch-dest` precedes `user-agent`; `accept-encoding` last; no `sec-ch-ua*`).
2. **Scheme- & Context-Gated `Accept` / `Accept-Encoding`:** Verified in [`chromium/net/http/http_request_headers.cc`](https://raw.githubusercontent.com/chromium/chromium/main/net/http/http_request_headers.cc):
   - Over **HTTPS or `localhost`**: `gzip, deflate, br, zstd` (Chrome 123+, Firefox 126+, Safari 26.3+ capture).
   - Over **remote plaintext HTTP**: **`gzip, deflate` only** (`br` and `zstd` suppressed against transparent proxies).
   - With a **`Range` header**: overridden to `identity`.
   - **Chrome 155+ document `Accept`:** Added **`image/jxl`** (`text/html,application/xhtml+xml,application/xml;q=0.9,image/jxl,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7`), whereas image, script, and `fetch()` subrequests emit distinct `Accept` values.
3. **Fetch Metadata ([W3C WD `2026-09-21`](https://www.w3.org/TR/2026/WD-fetch-metadata-20260921/)):** Sent only to potentially trustworthy origins (`https:` or loopback): `Sec-Fetch-Site` (`none`, `same-origin`, `same-site`, `cross-site`), `Sec-Fetch-Mode`, `Sec-Fetch-Dest`, and `Sec-Fetch-User: ?1` (only on qualifying user-activated navigations—sending `?1` on an API fetch with `Sec-Fetch-Dest: empty` or `Sec-Fetch-Site: none` on a page-initiated subrequest violates W3C state invariants).
4. **User-Agent Reduction & Client Hints ([WICG UA-CH (2026-10-26)](https://wicg.github.io/ua-client-hints/), [RFC 8942](https://www.rfc-editor.org/rfc/rfc8942.html)):**
   - Chromium freezes OS patch versions (`Windows NT 10.0; Win64; x64`, `Intel Mac OS X 10_15_7`) and zeroes minor/build/patch version digits (`Chrome/159.0.0.0`).
   - Low-entropy hints (`Sec-CH-UA`, `Sec-CH-UA-Mobile`, `Sec-CH-UA-Platform`) are emitted by Chromium on trustworthy origins, using a **deterministic GREASE brand and permutation order derived from `major_version`** (e.g., Chrome 155 `"Not(A:Brand";v="24"`, Chrome 156 `"Not:A-Brand";v="8"`, Chrome 157 `"Not-A.Brand";v="99"`).
   - Servers may demand high-entropy hints (`Sec-CH-UA-Full-Version-List`, `Arch`, `Bitness`, `Platform-Version`, `Model`) via `Accept-CH` and force an immediate retry via `Critical-CH`; simple HTTP clients that ignore `Critical-CH` expose themselves, whereas Firefox and Safari legitimately never send `Sec-CH-UA*`.

---

### 2.5 Network Intelligence & JA4+ Licensing / Patent Boundaries

#### Cloudflare Signals Intelligence (`cf.bot_management.ja4_signals`)

Cloudflare computes hourly global population statistics per JA4 fingerprint and exposes **exactly 10 documented machine-readable fields** ([Cloudflare Signals Intelligence Docs (updated 2026-08-26)](https://developers.cloudflare.com/bots/additional-configurations/ja3-ja4-fingerprint/signals-intelligence/)):

| Field | Documented Definition | Interpretation & Pitfalls |
|---|---|---|
| `h2h3_ratio_1h` | **(HTTP/2 + HTTP/3 requests) / all requests** for this JA4 | **Does NOT measure HTTP/3 divided by HTTP/2.** Low values reflect high HTTP/1.x share; cannot by itself prove why a cohort stayed on HTTP/1.x. |
| `browser_ratio_1h` | Fraction of requests with browser-based User-Agents | Not a probability that the current request is human; sharp divergence on non-browser JA4s marks UA spoofing. |
| `heuristic_ratio_1h` | Fraction of requests with `detection_source == "heuristics"` | High share signals globally abused or impersonated stacks. |
| `cache_ratio_1h` | Fraction of **cacheable** responses (need not be cache hits) | Full browsers fetch static JS/CSS/images (high ratio); HTML/API-only scrapers cluster low. |
| `reqs_rank_1h` / `reqs_quantile_1h` | Global hourly request-volume rank (lower = more) & quantile (higher = more) | Rare/custom TLS stacks (unpatched relays, boutique forks) stand out from mainstream browser populations. |
| `ips_rank_1h` / `ips_quantile_1h` | Distinct client-IP diversity rank & quantile | Separates concentrated datacenter emitters from broad consumer populations. |
| `uas_rank_1h` | Distinct User-Agent diversity rank | Real browser JA4s map to tight UA cohorts; shared scraping libraries show anomalous diversity or rigid single-UA uniformity. |
| `paths_rank_1h` | Distinct URL path diversity rank | Differentiates narrow endpoint scraping from general browsing. |

- **Critical documentation boundaries:** The `ja4_signals` object or JA4 string can be **absent** (e.g., plaintext HTTP or skipped Bot Management)—absence must not be conflated with a measured `0`. Product overviews mention error rates and known-bot shares conceptually, but the Worker schema exposes **no** fields named `error_ratio_1h` or `bot_ratio_1h`. Cloudflare's count of **50 new HTTP/2 & TLS extension heuristics** was a self-reported September 2025 engineering disclosure covering June–September 2025 (alongside per-customer baselines flagging 138M scraping requests in 24h across 5 beta zones, 34% missed globally), not a December 2026 inventory.

#### FoxIO JA4 vs. JA4+ Licensing & Verified Patent Record (as of 2026-12-08)

Direct inspection of `FoxIO-LLC/ja4` license texts ([`LICENSE-JA4`](https://github.com/FoxIO-LLC/ja4/blob/main/LICENSE-JA4), [`LICENSE`](https://github.com/FoxIO-LLC/ja4/blob/main/LICENSE), [`License FAQ.md` (updated 2026-07-21)](https://github.com/FoxIO-LLC/ja4/blob/main/License%20FAQ.md)) and the European Patent Office publication server establishes a sharp legal boundary:

- **JA4 (TLS Client Fingerprinting ONLY):** Licensed under **BSD-3-Clause** (`Copyright (c) 2026 FoxIO`, preserving notice, disclaimer, and non-endorsement clauses). FoxIO states *(self-reported)* that it has no patent claims on client TLS JA4 and does not plan to pursue them. Safe for commercial, SaaS, and open-source use.
- **All other JA4+ methods (`JA4S`, `JA4H`, `JA4L`, `JA4LS`, `JA4X`, `JA4T`, `JA4TS`, `JA4TScan`, `JA4Scan-TLS`/`QUIC`, `JA4D`/`D6`, `JA4E`, `JA4SSH`, `JA4N`):** Governed by **FoxIO License 1.1** (source-available, non-OSI):
  - *Permitted ("non-commercial"):* Personal use, academic R&D, educational use, and **internal business use** that does not monetize the software.
  - *Restricted without commercial OEM license:* Selling JA4+ in a product, offering it as a hosted/managed service, providing paid support, or **indirect monetization**—the FAQ explicitly asserts FoxIO's view that using JA4+ *"to provide value to paying customers, even without exposing JA4+ fingerprints directly to those customers"* requires an OEM agreement.
  - *OSS integration rules:* Permissive OSS (MIT/BSD/Apache-2.0) may include JA4+ only while preserving FoxIO License 1.1 notices (passing restrictions downstream); GPL/AGPL software may interoperate only *"at arm's length"* (IPC, pipes, sockets, separate plugin).
- **Verified Primary Patent Publication:** On **2026-04-08**, the European Patent Office published **EP 4 721 364 A1** (application **`24812046.1`**, international filing **`PCT/US2024/031319`**, **`WO 2024/243601`**), applicant **Foxio, LLC**, titled *"SYSTEMS AND METHODS FOR NETWORK TRAFFIC FINGERPRINTING AND ASSOCIATED SECURITY ACTIONS"* ([EPO Publication Server](https://data.epo.org/publication-server/rest/v1.2/publication-dates/20260408/patents/EP4721364NWA1/document.html)). U.S. publication **`US 2024/0396914 A1`** appears in secondary mirrors ([Google Patents](https://patents.google.com/patent/US20240396914A1/en)). Because FoxIO License 1.1 §3 limits its patent grant to non-commercial use and pending/granted method claims can cover clean-room reimplementations, embedding JA4+ methods beyond client TLS JA4 in commercial products carries patent risk pending legal review or an OEM license. *(Note: Publication of an A1 application confirms filing and disclosure; it does not establish grant, enforceability, or claim scope.)*

---

## 3. State of the Art & Latest Developments (Late 2025 – December 2026)

| Date | Milestone | Verified Primary Source |
|---|---|---|
| **2025-09-23** | Cloudflare launches per-customer behavioral bot defenses; discloses 50+ HTTP/2 & TLS extension heuristics added since June 2025 and 11B weekly residential-proxy requests | [Cloudflare Blog](https://blog.cloudflare.com/per-customer-bot-defenses/) |
| **2025-10-29** | **RFC 9881** published: X.509 PKI Algorithm Identifiers for ML-DSA | [RFC Editor](https://www.rfc-editor.org/rfc/rfc9881.json) |
| **2025-12** | **RFC 9847** published: IANA Registry Updates for TLS and DTLS | [RFC Editor](https://www.rfc-editor.org/rfc/rfc9847.json) |
| **2026-02** | **NDSS 2026 (*Beyond RTT*)** demonstrates adversarial traffic-scheduling recall drop from 99% -> 8% on >110,000 EarnApp proxy connections | [NDSS 2026 Paper](https://www.ndss-symposium.org/wp-content/uploads/2026-f2086-paper.pdf) |
| **2026-03-03** | **RFC 9848** (ECH DNS Bootstrap) & **RFC 9849** (TLS Encrypted Client Hello `0xfe0d`) published | [RFC 9848](https://www.rfc-editor.org/rfc/rfc9848.json) · [RFC 9849](https://www.rfc-editor.org/rfc/rfc9849.json) |
| **2026-04-08** | EPO publishes Foxio, LLC patent application **EP 4 721 364 A1** (`24812046.1`, `PCT/US2024/031319`, `WO 2024/243601`) | [EPO Publication](https://data.epo.org/publication-server/rest/v1.2/publication-dates/20260408/patents/EP4721364NWA1/document.html) |
| **2026-04-20** | `0x676e67/btls` `v0.5.6` released (pinned BoringSSL `91a66a59`, `2025-11-04`; predates ML-DSA & `0x12e0`) | [GitHub `btls`](https://github.com/0x676e67/btls/releases/tag/v0.5.6) |
| **2026-05-12** | BoringSSL adds experimental `TLSEXT_TYPE_server_padding` (`4832` / `0x12e0`) in commit `3c6ffab1` | [BoringSSL Commit](https://boringssl.googlesource.com/boringssl/+/3c6ffab1743dc0d1f1d43f91e6084be627ca1995%5E%21/) |
| **2026-07-11** | **RFC 9846** published: TLS 1.3bis (superseding RFC 8446); FoxIO updates `License FAQ.md` (`2026-07-21`) | [RFC 9846](https://www.rfc-editor.org/rfc/rfc9846.json) · [FoxIO FAQ](https://github.com/FoxIO-LLC/ja4/blob/main/License%20FAQ.md) |
| **2026-08-10** | **RFC 10024** published: Hybrid ECDHE–ML-KEM (`X25519MLKEM768` = `0x11ec`), obsoleting `0x6399` | [RFC 10024](https://www.rfc-editor.org/rfc/rfc10024.json) |
| **2026-08-26–31** | Cloudflare updates Signals Intelligence docs (`08-26`), FoxIO fixes Rust JA4H pseudo-header bug in PR `#309` (`08-27`), and Cloudflare launches **Adaptive Intelligence** retiring numbered ML releases after **v9** (`08-31`) | [Cloudflare Changelog](https://developers.cloudflare.com/changelog/post/2026-08-31-adaptive-intelligence/) · [FoxIO PR #309](https://github.com/FoxIO-LLC/ja4/pull/309) |
| **2026-09–10** | Chrome 151–156 roll out ML-DSA (`0x0904`–`0x0906`), `0xca34` Trust Anchor IDs, sigalg GREASE, `image/jxl` (155+), and field-trial `0x12e0`; `btls@main` bumps BoringSSL to `427ec40c` (`2026-09-29`, unreleased); **IMC 2026** publishes 5-year QUIC server study (`2026-10-12`) | [BoringSSL `427ec40c`](https://github.com/google/boringssl/commit/427ec40cc8edc545253289232e885708c409e5ea) · [IMC 2026](https://portal.fis.tum.de/en/publications/a-quic-look-back-longitudinal-internet-scale-deployment-and-trans/) |
| **2026-11-10–18** | `wreq-util` `v0.2.1` (`11-10`, zstd patch only, still `Chrome149`); `tls-client` `v1.18.1` (`11-11`, `chrome_154` + `0xca34` + `safari_27_2`); FoxIO removes Python/Rust collectors in unification commit `a9fcfd21` (`11-17`); IANA registers temporary `trust_anchors` `51764` (`0xca34`, `11-18`) | [`tls-client` v1.18.1](https://github.com/bogdanfinn/tls-client/releases/tag/v1.18.1) · [IANA ExtensionType CSV](https://www.iana.org/assignments/tls-extensiontype-values/tls-extensiontype-values-1.csv) |
| **2026-11-23–27** | FoxIO adds IPv6 Hop Limit to JA4L (`dccfdd6e`), fixes JA4L latency (`#343`) & JA4S ALPN (`#344`); `draft-ietf-tls-mldsa-06` enters RFC Editor queue (`11-24`); `wreq` `v0.16.5` (`11-25`); `cloudflare/boring` `v5.6.1` (`11-27`) | [FoxIO PR #343](https://github.com/FoxIO-LLC/ja4/pull/343) · [IETF `tls-mldsa`](https://datatracker.ietf.org/doc/draft-ietf-tls-mldsa/) |
| **2026-12-01–04** | OpenSSL `4.1.1`/`4.0.4`/`3.5.10` ECH HRR security fix (`12-01`); `draft-ietf-tls-trust-anchor-ids-08` (`12-02`); Google announces **March 15, 2027** ECDSA P-256 CA distrust & Mozilla announces P-384 classical promotion + private-PKI PQ auth (`12-03`); `rustls` `0.23.48` & `mozilla/neqo` `v0.37.0` (`12-03`); `wreq-util@main` active (`Chrome157` + ML-DSA + `0xca34` landed, unreleased) | [Google HTTPS Post](https://blog.google/security/keeping-https-connections-safe-in-chrome/) · [Mozilla PQ Post](https://blog.mozilla.org/en/mozilla/post-quantum-transition/) · [OpenSSL Releases](https://github.com/openssl/openssl/releases) |
| **2026-12-11** | Cloudflare Rulesets exposes **`cf.tls_client_key_exchange_group`** (`X25519MLKEM768`, `X25519`, `P-256`) for WAF custom rules; **`rustls` `0.23.49`** shifts default TLS 1.3 client key shares from `X25519MLKEM768` + `X25519` to `X25519MLKEM768` + `SECP384R1` | [Cloudflare Changelog](https://developers.cloudflare.com/changelog/post/2026-12-11-tls-client-key-exchange-group/) · [`rustls` `0.23.49`](https://github.com/rustls/rustls/releases/tag/v%2F0.23.49) |
| **2026-12-07–08** | `curl-impersonate` `v2.4.2` (`12-07`, `chrome154`/`firefox160`/`safari270` + raw QUIC TP); `apify/impit` `js-0.14.10` (`12-08`, Chrome 116–157 & Firefox 128–158 HTTP/2 `SETTINGS` parity); Firefox Stable **`162.0`** / ESR **`153.9.0esr`**; Chrome Windows Stable **`159.0.8154.59`**, Linux Stable & CfT **`158.0.8127.107`**; Go **`1.27.4`** | [`apify/impit` `js-0.14.10`](https://github.com/apify/impit/releases/tag/js-0.14.10) · [Mozilla Versions](https://product-details.mozilla.org/1.0/firefox_versions.json) · [Chrome for Testing](https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions.json) |

*Policy distinction:* Google's `2026-12-03` announcement concerns **March 15, 2027** (Chrome 164+) trust in **ECDSA P-256 CA keys** (root/intermediate certificates), and Mozilla's `2026-12-03` post announces a planned **P-384** classical fallback promotion plus private-PKI PQ auth—neither altered December 2026 public-web TLS ClientHello group negotiation on `2026-12-08`.

---

## 4. Comparative Reference Matrices

### 4.1 Browser Wire Profiles (Verified & Provenance-Tagged, December 2026)

*Provenance rule:* OS, enterprise policy, field-trial cohort, ECH config, and resumption all modify observed frames. Entries below distinguish **first-party source/docs** from **third-party wire captures** (`apify/impit`, `curl-impersonate v2.4.2`).

| Attribute | Chrome 155–159 (Chromium / BoringSSL) | Firefox 158–162 (Gecko / NSS + Neqo) | Safari 26–27 (WebKit / Apple `Network.framework`) |
|---|---|---|---|
| **Stable channel (`2026-12-08`)** | Win `159.0.8154.59`; Linux & CfT `158.0.8127.107` *(first-party feeds)* | `162.0` / ESR `153.9.0esr` *(first-party feed)* | Safari 26.x / 27.x (macOS 26/27, iOS 26/27) |
| **TLS Ciphers (excl. GREASE)** | 15 (3 TLS 1.3 + 12 TLS 1.2) | 15 (158+ dropped `0xc009`/`0xc00a`; was 17) *(capture)* | 20 (includes 3DES legacy suites in `safari270` capture) *(capture)* |
| **TLS GREASE (RFC 8701)** | Ciphers, 2 extensions, groups, key_share, versions, **sigalgs index 0 (152+)** | **None** | Ciphers, extensions, groups, key_share, versions *(capture)* |
| **TLS Extension Order** | **Randomly permuted** per connection *(source)* | **Fixed** over TCP (`0-23-65281-10-11-35-16-5-34-18-51-43-13-45-28-27-65037`) *(capture)* | **Fixed** (`0-23-65281-10-11-16-5-13-18-51-45-43-27`) *(capture)* |
| **PQ Key Share (`0x11ec`)** | `X25519MLKEM768` + `X25519` (+ GREASE share) *(source)* | `X25519MLKEM768` + `X25519` + `P-256` (FFDHE dropped in 158+) *(source/capture)* | `X25519MLKEM768` default on iOS/macOS 26+ TCP TLS *(Apple docs)*; classical over H3 in `safari270` *(capture)* |
| **ML-DSA (`0x0904`–`0x0906`)** | **Yes** (Chrome 151+, head of `signature_algorithms`) *(source/capture)* | Not observed in Firefox 158–160 public captures | Not observed in `safari270` capture |
| **ECH GREASE (`0xfe0d`)** | **Yes** (RFC 9849) | **Yes** (RFC 9849) | **No** *(omitted in `safari270` capture)* |
| **ALPS** | **Yes**, codepoint **`17613`** (`0x44cd`) *(source)* | **No** | **No** |
| **Trust Anchors (`0xca34`)** | **Yes** (152+: 28 IDs; shuffled 152–153, sorted 154+) *(source/capture)* | **No** | **No** |
| **`server_padding` (`0x12e0`)** | Field-trial gated (`18` vs. `17` extensions in 156+) *(source/Proving Ground)* | **No** | **No** |
| **`compress_certificate` (`27`)** | `brotli` (`2`) | `zlib, brotli, zstd` (`1, 2, 3`) *(capture)* | `zlib` (`1`) *(capture)* |
| **Firefox-only TLS Extensions** | None | `delegated_credential` (`34`), `record_size_limit` (`28` = `16385`) | None |
| **HTTP/2 `SETTINGS`** | `1:65536;2:0;4:6291456;6:262144` (no `MAX_FRAME_SIZE`) | `1:65536;2:0;4:131072;5:16384` (no `MAX_HEADER_LIST_SIZE`) | `2:0;3:100;4:2097152;9:1` (HPACK `4096` default) *(capture)* |
| **HTTP/2 `WINDOW_UPDATE`** | `15663105` | `12517377` | `10420225` *(capture)* |
| **HTTP/2 Pseudo-Headers** | `:method,:authority,:scheme,:path` (`m,a,s,p`) *(Chromium 158 source)* | `:method,:path,:authority,:scheme` (`m,p,a,s`) *(Firefox 162 source)* | `:method,:scheme,:authority,:path` (`m,s,a,p` in `safari270` capture; was `m,s,p,a` in Safari 10.1–17) |
| **QUIC / HTTP/3 `SETTINGS`** | `1:65536;6:262144;7:100;51:1;GREASE` + TP `0x3128="ORIG"` *(capture)* | Neqo QPACK + RFC 9000 GREASE TP | `1:16383;7:100;GREASE` + `idle=300000`, `cid_limit=64` *(capture)* |
| **`Accept-Encoding` (HTTPS / HTTP)** | `gzip, deflate, br, zstd` / `gzip, deflate` *(Chromium source)* | `gzip, deflate, br, zstd` / `gzip, deflate` | `gzip, deflate, br, zstd` (26.3+) / `gzip, deflate` *(capture)* |
| **Client Hints (`Sec-CH-UA*`)** | **Yes** (GREASE brand + `Accept-CH`/`Critical-CH`) | **No** | **No** |
| **Distinctive HTTP Headers** | `image/jxl` in `Accept` (155+), `priority: u=0, i` | `te: trailers` on H2, `priority: u=0, i` | `sec-fetch-dest` before `user-agent`, `accept-encoding` last *(capture)* |

### 4.2 TLS & HTTP Programmatic / Impersonation Stacks (Verified 2026-12-08)

| Library / Stack | Latest Verified Version (Date) | Underlying Crypto / H2 / H3 | GREASE | Ext Order / Permute | PQ (`0x11ec`) | ML-DSA / `0xca34` / `0x12e0` | ALPS (`17613`) | Fidelity, Limits & Release Status |
|---|---|---|---|---|---|---|---|---|
| **`0x676e67/btls`** | `v0.5.6` (`2026-04-20`); **`main` BoringSSL `427ec40c` (`2026-09-29`)** | Hard fork of `boring` + patched BoringSSL | Yes | Both fixed & permute | Yes | **`v0.5.6`:** `0xca34` via raw FFI only, no ML-DSA/`0x12e0`; **`main` BoringSSL:** **all three present** | Yes (`17513`/`17613`; payload via FFI) | Exposes `SSL_CTX_set_extension_order`, `record_size_limit`, `delegated_credentials`, `preserve_tls13_cipher_list`. Unreleased `main` is the direct unblock for Goodfetch `#1624`. |
| **`cloudflare/boring`** | `v5.6.1` (`2026-11-27`) | BoringSSL (`2026-10-20`) | Yes | Permute only | Yes | Underlying BoringSSL has all three | Raw FFI only | Lacks fixed extension order (Firefox/Safari), key-share control, `record_size_limit`, `delegated_credentials`, and TLS 1.3 cipher-order preservation; `links = "boringssl"` collides with `btls-sys`. |
| **`wreq` + `wreq-util`** | `wreq` `v0.16.5` (`2026-11-25`); `wreq-util` `v0.2.1` (`2026-11-10`); **`wreq-util@main` (`2026-12-04`)** | `btls` + forked `http2` | Yes | Both | Yes | **Released `v0.2.1`:** caps at **`Chrome149`** (no ML-DSA/`0xca34`). **Unreleased `main`:** **`Chrome157`** with ML-DSA, dynamic sigalg GREASE & `chromium-roots`-backed `0xca34`! | Yes | Fast, ~8 MiB RSS; no HTTP/3 impersonation yet. Lag on crates.io is a **release-packaging bottleneck** waiting on a coordinated `btls`/`wreq`/`wreq-util` cut. |
| **`apify/impit`** | `js-0.14.10` (`2026-12-08`) / `py-0.15.4` (`2026-12-02`) | Patched `rustls` + `apify/h2` (`0.4.13`) | Yes (static sigalg GREASE) | Configurable | Yes | ML-DSA + **13 roots only** of `0xca34` (deliberately omits 15 intermediates for chain-verify safety); omits `0x12e0` | Yes (`17613`) | **Newest released Chrome/Firefox profiles (`chrome_157`, `firefox_158`)** and fixed H2 `SETTINGS` on `2026-12-08`. **Caveat:** uses process-wide env vars for H2 settings/pseudo-header order, so distinct profiles in one process collide. |
| **`lexiforest/curl-impersonate` / `curl_cffi`** | `v2.4.2` (`2026-12-07`) / `v0.17.1b1` (`2026-11-29`) | Patched BoringSSL + `nghttp2` + patched `ngtcp2`/`nghttp3` | Yes (incl. sigalgs) | Both | Yes | ML-DSA + full 28 `0xca34` IDs in `chrome154` | Yes (`17613`) | **Best-in-class QUIC/HTTP/3 impersonation** (`ngtcp2_conn_set_local_transport_params_raw`, `chrome154`, `firefox160`, `safari270`). |
| **`refraction-networking/utls` + `bogdanfinn/tls-client`** | `utls` `v1.8.2` (`2026-01-13`); `tls-client` `v1.18.1` (`2026-11-11`) | Go `crypto/tls` fork | Yes | Configurable | Yes | `tls-client` `v1.18.1` adds `chrome_154` (`0xca34` from Chrome Root Store) & `safari_27_2` | Yes | Wide profile library; H3 settings fidelity remains partial (most profiles omit full browser H3 `SETTINGS`). |
| **`rustls`** | `v0.23.48` (`2026-12-03`) | `aws-lc-rs` / `ring` | **No** | Fixed (rustls) | Default (`aws-lc-rs`) | No | **No** | Distinct JA4; unsuitable for browser mimicry without deep forks (`impit`). |
| **OpenSSL** | `4.1.1` / `4.0.4` / `3.5.10` (`2026-12-01`) | Native TLS / QUIC / ECH | **No** | Fixed (OpenSSL) | 3.5+ / 4.x | 3.5+ / 4.x | **No** | Distinct OpenSSL JA4; `4.1.1` fixed ECH HRR SNI bypass. |
| **Go `crypto/tls`** | `go1.27.4` (2026) | Go stdlib | **No** | Fixed (Go) | Default (1.24+; +2 hybrids in 1.26) | No | **No** | Distinct Go JA4; widely flagged when paired with browser UAs. |
| **`apify/got-scraping`** | `v4.2.1` (`2026-02-24`) | Node TLS (OpenSSL) + `http2-wrapper` | No | OpenSSL | Node/OpenSSL | No | No | Goodfetch lab recorded **mid-session JA4 mutation** (15 -> 23 ciphers); stale since Feb 2026. |

### 4.3 Fingerprinting Conventions & Licensing Summary

| Convention | Layer | Primary Inputs | Strengths | Blind Spots & Failure Modes | License / Legal Status (`2026-12-08`) |
|---|---|---|---|---|---|
| **`p0f` v3** | L3/L4 | IP ver/TTL/DF/ID, TCP SYN window/MSS/wscale/options/quirks | OS, MTU/link constraints, NAT anomalies | Sees proxy OS behind `CONNECT`/SOCKS5; aging signature DB | LGPL-2.1 |
| **`JA3` / `JA3S`** | L5/L6 | Unsorted TLS ver, ciphers, ext order, groups, EC point formats (MD5) | Compact; deterministic for fixed-order stacks | **Broken on Chrome/Chromium** since Jan 2023 permutation; ignores ALPN, SNI, sigalgs, QUIC | BSD-3-Clause |
| **`JA4`** | L5/L6 | Proto (`t`/`q`/`d`), ver, SNI, counts, ALPN, sorted ciphers, sorted exts + ordered sigalgs (SHA-256/12) | Permutation-resilient; readable prefix; covers QUIC & DTLS | Ignores `supported_groups`, `key_share`, ALPS payload, `0xca34` IDs, QUIC TP values; shifts on resumption (`0x0029`) unless normalized to `ja4_base` | **BSD-3-Clause** (non-patent statement) |
| **`JA4T` / `JA4TS`** | L4 | TCP SYN / SYN-ACK window, option kind order, MSS, wscale (+ retrans/RST) | Exposes OS mismatch, link-MTU constraints, server backoff profiles | Sees proxy OS behind `CONNECT`/SOCKS5; MSS is not unique per VPN | **FoxIO License 1.1** (patent pending; EP 4 721 364 A1) |
| **`JA4L` / `JA4LS`** | L4–L6 | TCP vs. TLS/QUIC half-RTT + TTL/Hop Limit + `delta` ratio | Physics-grounded split-termination signal | Jitter on cellular/satellite; vulnerable to adversarial traffic scheduling (NDSS '26); collector-schema dependent | **FoxIO License 1.1** (patent pending; EP 4 721 364 A1) |
| **Akamai HTTP/2** | L7 | `SETTINGS` IDs/vals/order, stream-0 `WINDOW_UPDATE`, legacy `PRIORITY`, pseudo-header order | Exposes HTTP/2 libraries even when TLS is mirrored | Requires TLS termination; misses RFC 9218 `Priority` header if third field only | Published technique (Black Hat EU 2017) |
| **`JA4H`** | L7 | Method, HTTP ver, cookie/referer flags, eligible header count, lang, ordered headers, sorted cookies | Captures header order, casing & cookie structure across H1/H2 | Sensitive to request type (navigation vs. `fetch()`); `JA4H_d` is linkable session PII | **FoxIO License 1.1** (patent pending; EP 4 721 364 A1) |
| **QUIC TP / H3 `SETTINGS`** | L5–L7 | Extension `57` raw params/order/GREASE + H3 control `SETTINGS` | Separates browsers and libraries over UDP | Server TP & H3 `SETTINGS` encrypted on wire; absent on TCP-only fallback | IETF RFCs 9000 / 9114 / 9204 |

### 4.4 L3/L4 OS & Encapsulation Path Constraints

| Environment / Path | Typical Initial TTL | Typical MSS (IPv4) | Typical MTU | Representative `JA4T` / Option Layout *(non-unique constraints)* |
|---|---|---|---|---|
| **Windows 10/11 (Ethernet)** | `128` | `1460` | `1500` | `64240_2-1-3-1-1-4_1460_8` (no Timestamps `8`) |
| **Linux 5.x–6.x / Ubuntu (Ethernet)** | `64` | `1460` | `1500` | `65535_2-4-8-1-3_1460_8` or `64240_2-4-8-1-3_1460_7` |
| **macOS / iOS (XNU)** | `64` | `1460` | `1500` | `65535_2-1-3-1-1-8-4-0-0_1460_6` (trailing `0-0`) |
| **AWS EC2 Linux (VPC Jumbo)** | `64` | `8961` | `9001` | `62727_2-4-8-1-3_8961_7` |
| **PPPoE Residential** | Client OS | `1452` | `1492` | Client OS options with MSS `1452` |
| **GRE Tunnel (IPv4)** | Client OS | `1436` | `1476` | Client OS options with MSS `1436` |
| **WireGuard VPN (default IPv4)** | Client OS | `1380` | `1420` | Client OS options with MSS `1380` |
| **HTTP `CONNECT` / SOCKS5 Proxy** | **Proxy OS TTL** | **Proxy link MSS** | **Proxy MTU** | **Proxy OS `JA4T`** + elevated `JA4L_delta` ($\text{TLS RTT} \gg \text{TCP RTT}$) |

---

## 5. Defense vs. Automation Engineering Trade-offs & Goodfetch Alignment

### 5.1 Architectural Trade-offs

1. **Browser-Native Execution vs. Standalone HTTP Impersonation:**
   - Pure HTTP clients (`wreq`, `impit`, `curl_cffi`) cost ~1–2 ms CPU and ~8–10 MiB RSS per worker versus an order of magnitude more memory and startup overhead for full Chromium ([`http-transport-2026-10-09.md`](../../../lab/reports/http-transport-2026-10-09.md)). However, standalone impersonation faces a structural **freshness treadmill**: between Chrome 150 and 159 alone, Chromium added ML-DSA (`0x0904`–`0x0906`), `0xca34` Trust Anchor IDs (including a trust-store verification trap for intermediate IDs and a Chrome 154 sorting change), sigalg GREASE, `image/jxl`, and field-trial `0x12e0`. Issuing requests from inside the Session's browser (`browser_fetch`) inherits exact TLS, QUIC/HTTP/3, HTTP/2, header order, Client Hints, and cookie jar parity by construction.
2. **Terminating TLS Relay + Byte-Forwarding vs. HTTP Re-Emission ([ADR 0124](../../../../docs/adr/0124-collies-tls-relay-links-wreqs-boringssl-but-not-wreq-and-forwards-the-browsers-own-http2.md)):**
   - When per-domain certificate exceptions or pins ([ADR 0042](../../../../docs/adr/0042-certificate-exceptions-per-domain-pinned-and-relayed-to-browsers.md)) require TLS termination, re-emitting HTTP through an HTTP client crate destroys HTTP/2 frame fidelity (HPACK dynamic table, priorities, WebSockets, trailers) and bloats Collie's binary (+3.30 MB raw for bare `wreq` vs. +1.43 MB raw for `btls` + `tokio-btls`). Parsing the browser's `ClientHello`, mirroring every parameter via `btls`, finishing the browser handshake with the server's chosen ALPN, and forwarding decrypted HTTP/2 bytes verbatim is architecturally optimal for TCP/TLS—with the sole operational requirement of keeping `btls`'s BoringSSL synchronized with the pinned browser build.
3. **The QUIC / HTTP/3 Proxy & Relay Blind Spot:**
   - Commercial proxy pools still predominantly tunnel TCP (`CONNECT`/SOCKS5) rather than UDP (MASQUE / RFC 9298 `CONNECT-UDP`), and Goodfetch's ADR 0124 relay operates over TCP streams. Proxied or relayed browser sessions therefore fall back to HTTP/2 over TCP even when origins advertise `Alt-Svc: h3`. While enterprise UDP/443 blocks limit hard false-positive blocks on HTTP/2-only traffic, HTTP/3 conformance requires a separate QUIC-capable observation and relay path.
4. **Session Identity Stability & Multi-Layer Correlation ([ADR 0021](../../../../docs/adr/0021-standard-access-by-default-and-escalation-by-new-session.md)):**
   - Changing proxy exit, egress host, or access mode mid-session breaks IP/`JA4T`/cookie continuity. ADR 0021's invariant—*every access-mode, identity-profile, or proxy change opens a new Session*—aligns directly with modern cross-layer session enforcement. Simultaneously, defenders must remember that layers **share common causes** (a single terminating proxy changes TCP, TLS, and HTTP simultaneously): treating correlated layers as independent Bayesian votes overstates classifier confidence.
5. **Licensing & Governance Guardrails ([ADR 0018](../../../../docs/adr/0018-permissive-license-private-components-only-for-legal-exposure.md), [ADR 0150](../../../../docs/adr/0150-the-token-service-and-sensor-data-adapters-join-the-private-component-the-wording-list-grows-and-the-framework-takes-no-solving-logic.md), [`wording.toml`](../../../../wording.toml)):**
   - Client TLS **JA4** (BSD-3-Clause) and RFC/Akamai HTTP/2 observations are unencumbered for Goodfetch's open-core and commercial offerings. Never embed **JA4H**, **JA4T**, or **JA4L** code or FoxIO-claimed methods (EP 4 721 364 A1) into commercial/hosted Goodfetch products without legal review or a FoxIO OEM license; continue using raw unencumbered primitives (e.g., direct header-order comparison in [`proving-ground/src/access/consistency.rs`](../../../../proving-ground/src/access/consistency.rs)). A matching TLS fingerprint never confers application-layer authorization.

### 5.2 Owned-Origin Measurement & Classifier Evaluation Rigor

- **Measurement design:** Pair direct and relayed runs on the identical browser binary, OS, launch flags, request type, and network profile (aligned with [ADR 0074](../../../../docs/adr/0074-the-goodfetch-chromium-is-gated-where-it-is-built-against-a-control-build-of-the-same-revision.md)'s same-revision Chromium control build and [`proving-ground/README.md`](../../../../proving-ground/README.md)). Record cold vs. returning connections separately; distinguish offered PSK, accepted PSK, and early data; retain raw decoded offers alongside canonical `JA4` so later decoder fixes can be audited; join layers by connection ID + request ID + timestamp + vantage point (never IP alone, which merges shared NATs and splits migrating QUIC connections).
- **Classifier evaluation:** Require ground truth independent of the fingerprint. Split train/eval sets by **time and installation/site** (random per-request splits leak long-lived HTTP/2 connections across folds). Report FPR/FNR at the operational decision unit with denominators and coverage—explicitly separating direct users, legitimate VPNs, corporate proxies, monitoring clients, and authorized automation (`identified` mode).

---

## 6. Reassessment of Prior Repository Research & Goodfetch Codebase Audit (Delta Since Oct–Nov 2026)

Audited against local working tree `8422b1fd6a` / `origin/main` `0968803a4f` on `2026-12-08`.

### 6.1 What Still Holds

- **ADR 0021, ADR 0035, ADR 0074, and ADR 0124 core design (read with amendments):** Escalation via new Session (`standard` default, real Chrome first in optional `stealth` delivery order per ADR 0035's Nov 11 note), same-revision Chromium build gating (ADR 0074), and Collie's `btls` terminating relay forwarding decrypted HTTP/2 bytes verbatim (ADR 0124, including the Oct 26 implementation note documenting raw FFI calls for `SSL_CTX_set1_requested_trust_anchors`, `SSL_add_application_settings` with Chrome 156's empty `h2` ALPS payload stored in [`pins.json`](../../../../crates/goodfetch-collie/src/pins.json), and a bounded 64-host per-Session upstream session cache via `SSL_set_session`) all remain architecturally sound. `cloudflare/boring` (`v5.6.1`) still lacks fixed extension order, `record_size_limit`, `delegated_credentials`, and TLS 1.3 cipher-order preservation, and still conflicts on Cargo `links = "boringssl"`.
- **Historical lab observations (`tls-fingerprint-2026-10-08.md`, `identity-2026-10-08.md`, `http-transport-2026-10-09.md`):** Valid as timestamped baselines. `apify/got-scraping` (`v4.2.1`) has had no release since `2026-02-24` (mid-session 15 -> 23 cipher mutation persists); stock `rustls` (`0.23.48`) still omits GREASE/ALPS/ECH GREASE/permutation; the Oct 8 GREASE postmortem diagnosis (Chrome 152+ per-connection `signature_algorithms` GREASE) is independently confirmed by `impit` and `wreq-util@main`. For self-contained historical traceability, the corrected **8-client Oct 8, 2026 lab baseline** (`tls-fingerprint-2026-10-08T19-32-26-736Z-f42991`, 3 blocks) and **D-identity cross-tier coherence results** (`identity-coherence-2026-10-08T19-32-36-456Z-419b62`) are preserved below:

| Lab Client (Oct 8, 2026) | Measured `JA4` | Ciphers Match Chrome | Chrome H2 Settings | Consistent Sessions | Identity-Coherence Gate (`identity-2026-10-08.md`) |
|---|---|---|---|---|---|
| `node-cdp` (Chrome) | `t13d1518h2_8daaf6152771_4980c97edce0` | Yes | Yes | 3/3 | **0 violations** (`session browser`, 5/5 verified across `identified` + `standard`, key rotation & revocation) |
| `rust-cdp` (Chrome) | `t13d1518h2_8daaf6152771_4980c97edce0` | Yes | Yes | 3/3 | Matches `node-cdp` identically across launches after GREASE fix |
| `impit-http` (Chrome emu, Oct 2026) | `t13d1516h2_8daaf6152771_afc95f72a295` | Yes (-2 exts) | No (`4096` vs `65536`) | 3/3 | **Blocked-by-contract:** **125 violations** (`identified`, added Chrome 124 Client Hints) / **50 violations** (`standard`) |
| `crawlee-http` (`got-scraping`) | `t13d1513h2_8daaf6152771_ff9cead5a15b` -> `t13d2313h2_24fc43eb1c96_ff9cead5a15b` | Mid-session swap (`15 -> 23`) | No | 2/3 | Fails intra-session invariance |
| `wreq-http` *(unconfigured)* | `t13d2811h2_257f3020b3a2_78e6aca7449b` | No (generic BoringSSL) | No | 3/3 | Baseline without emulation profile |
| `reqwest-http` / `spider-http` | `t13d1011h2_61a7ad8aa9b6_3a8073edd8ef` | No (`rustls`) | No | 3/3 | Identical `rustls` stack |
| `node-http` (`fetch`) | `t13d5212h1_b262b3658495_8e6e362c5eac` | No (HTTP/1.1) | — | 3/3 | **Blocked-by-contract:** **50 violations** across all variants (`HTTP/1.1` vs browser `HTTP/2`) |

  *(Across the same Oct 8 D-identity campaign, `policy-fixtures` verified all **132 cells** [11 variants × 2 profiles × 2 purposes × 3 tiers] on `robots.txt`, `Content-Signal`, TDMRep, `noai`, `402`/`403`/200-challenge stops, `Crawl-delay`, and `Retry-After`; `session-isolation` verified **18/18 cells**; `proxy-pool` verified **18/18 cells** with single-switch failover and `E_PROXY_EXHAUSTED` typed stops.)*
- **Prior pitfalls branch (`2026-10-16-common-pitfalls.md`) gap closed:** Direct reading of the original Akamai Black Hat EU 2017 white paper plus release-tagged Chromium `158.0.8127.107` and Firefox `162.0` C++ sources independently confirmed all Akamai serialization rules and pseudo-header orders.

### 6.2 What Drifted Since Oct–Nov 2026

| Area | Oct–Nov 2026 Repo Baseline | Verified State on `2026-12-08` | Impact on Goodfetch |
|---|---|---|---|
| **Browser Stable channels** | Chrome `156` (Collie pin [`156.0.8078.4`](../../../../crates/goodfetch-collie/src/pins.json)); Firefox `157.0.1` | Chrome Win `159.0.8154.59`, Linux & CfT `158.0.8127.107`; Firefox `162.0` (ESR `153.9.0esr`) | Collie's pin is 2–3 majors behind Stable; Foxhound's `wreq-util` default [`Profile::Chrome149`](../../../../crates/foxhound/goodfetch-fetch-tier/src/http_profile.rs#L25) is **9–10 majors behind Stable** (7 behind Collie's pin). |
| **`apify/impit` fidelity** | Lab measured `py-0.14.1` lagging at Chrome 151, HPACK `4096`, Chrome 124 Client Hints | **`js-0.14.10` (`2026-12-08`)** ships `chrome_157` / `firefox_158` (ML-DSA, 13-root `0xca34`, `image/jxl`) and **fixed HTTP/2 `SETTINGS` parity** via `apify/h2#6` (HPACK `65536`, dropped Chrome `MAX_FRAME_SIZE`). *Caveat:* process-wide env vars break multi-profile concurrency. | Prior HTTP/2 defect critique is **superseded**; `impit` leads released `wreq-util` by 8 Chrome majors, though it omits the 15 shipped intermediates in `0xca34` and uses static sigalg GREASE. |
| **`curl-impersonate` & `tls-client`** | `curl-impersonate` `v2.2.3` (`chrome150`); `tls-client` `v1.16.0` | `curl-impersonate` **`v2.4.2`** (`2026-12-07`: `chrome154` w/ 28 `0xca34` IDs + raw QUIC TP, `firefox160`, `safari270`); `tls-client` **`v1.18.1`** (`2026-11-11`: `chrome_154` + `0xca34`, `safari_27_2`) | Both significantly outpace published `wreq-util` `v0.2.1`. |
| **`btls` / `wreq` / `wreq-util`** | `Cargo.lock`: `btls 0.5.6`, `wreq 0.16.1+goodfetch.1`, `wreq-util 0.2.0+goodfetch.1` | Published: `wreq v0.16.5`, `wreq-util v0.2.1` (`Chrome149`), `btls v0.5.6`. **Unreleased `main`:** `btls@main` bumped BoringSSL to `427ec40c` (`2026-09-29`, has ML-DSA/`0xca34`/`0x12e0`), AND `wreq-util@main` added **`Chrome150`–`Chrome157`** with ML-DSA, dynamic sigalg GREASE & `chromium-roots`-backed `0xca34`! | The upstream Rust gap is now **release packaging**, not missing implementation—directly unblocking `#1624` and `#1175` once cut (or tracked via fork). |
| **Cloudflare Bot Management** | Stealth branch (`2026-10-10`) cited ML v8 & Sep 2025 heuristics | **Adaptive Intelligence (`2026-08-31`)** retired fixed numbered models after **v9** for auto-updating zones | Update internal threat-model docs away from static "v8+" framing. |
| **TLS Standards & Patent Record** | Draft citations; patent status "pending" (no primary record) | **RFCs 9846, 9847, 9848, 9849, 9881, 10024**; IANA `0xca34` (`2026-11-18`); FoxIO **EP 4 721 364 A1** (`2026-04-08`) | Update ADR/test comments to published RFCs and record EP 4 721 364 A1 in licensing reviews. |

### 6.3 Direct Actionable Codebase Findings (`#1624`, `rungs.rs`, `relay_fingerprint.rs`, `fingerprint.rs`, `client_hello.rs`)

1. **Extension `0x12e0` (`4832`) identified:** Verified in BoringSSL `tls1.h` as **`TLSEXT_TYPE_server_padding`**, explaining the two direct fixture hashes in [`proving-ground/src/crawl/rungs.rs`](../../../../proving-ground/src/crawl/rungs.rs#L72-L104) for pinned Chrome for Testing `156.0.8078.4`:

| Observed Producer & Launch Configuration | Resumption-Normalized `ja4_base` in `rungs.rs` |
|---|---|
| Pinned browser, Collie launch (`--disable-field-trial-config`) | `t13d1517h2_8daaf6152771_cb7bf5808d99` |
| Same pinned binary, built-in field trials enabled (adds `0x12e0`) | `t13d1518h2_8daaf6152771_4980c97edce0` |
| Collie terminating relay (`btls 0.5.6`, lacks ML-DSA & `0x12e0`) | `t13d1517h2_8daaf6152771_dcad5a053991` |

2. **Exact `#1624` / `#1175` unblock path & Collie-vs.-Foxhound asymmetry:**
   - **Collie's egress relay** ([`relay_fingerprint.rs`](../../../../crates/goodfetch-collie/tests/it/relay_fingerprint.rs#L30-L39)) *already mirrors `0xca34`* via raw FFI (`SSL_CTX_set1_requested_trust_anchors`), so its conformance test excludes only `EXTENSIONS_LEFT_OUT = [41, 42, 0x12e0]` and `SIGNATURES_NOT_SENDABLE = [0x0904, 0x0905, 0x0906]`.
   - **Foxhound's `wreq` HTTP fetch tier** ([`goodfetch-fetch-tier/tests/it/fingerprint.rs`](../../../../crates/foxhound/goodfetch-fetch-tier/tests/it/fingerprint.rs#L38-L45)) uses `wreq_util::Profile::Chrome149`, so it cannot send `0xca34` either (`UNSENDABLE_EXTENSIONS = [0xca34, 0x12e0]`, `UNSENDABLE_SIGNATURE_ALGORITHMS = [0x0904, 0x0905, 0x0906]`).
   - Because **`btls@main`** (BoringSSL `427ec40c`, `2026-09-29`) already contains `SSL_SIGN_ML_DSA_44/65/87`, `TLSEXT_TYPE_trust_anchors`, and `TLSEXT_TYPE_server_padding`, and **`wreq-util@main`** already contains `Chrome157` + ML-DSA + `0xca34`, bumping to the next coordinated `btls`/`wreq`/`wreq-util` release—then adding `0x0904`–`0x0906` to `signature_name()` and `0x12e0` to `BORINGSSL_EXTENSIONS` in [`egress_relay/terminate.rs`](../../../../crates/goodfetch-page/src/egress_relay/terminate.rs#L854-L967)—enables removing `RELAYED_BROWSER_JA4` from `rungs.rs` and clearing the exclusion lists in both integration tests (closing open issue `#1624`). *(Minor cleanup note: `BORINGSSL_EXTENSIONS` line 855–856 currently lists `0x4469` and `17_513`, which are identical.)*

3. **Specification deviations in Goodfetch's JA4 parsers:**
   - **Over-broad GREASE predicate:** Both [`proving-ground/src/client_hello.rs:87`](../../../../proving-ground/src/client_hello.rs#L87) (`value & 0x0f0f == 0x0a0a`) and [`rnd/lab/fixtures/tls-fingerprint.ts:4`](../../../lab/fixtures/tls-fingerprint.ts#L4) match 256 values instead of RFC 8701's 16 values (`value >> 8 == value & 0xff`). By contrast, [`crates/goodfetch-page/src/egress_relay/client_hello.rs:423`](../../../../crates/goodfetch-page/src/egress_relay/client_hello.rs#L423) implements the exact RFC 8701 check.
   - **Non-alphanumeric ALPN handling:** [`proving-ground/src/client_hello.rs:196-206`](../../../../proving-ground/src/client_hello.rs#L196-L206) and `tls-fingerprint.ts:37` omit FoxIO `JA4.md`'s ASCII-alphanumeric check (hex-nibble fallback for non-alphanumeric boundary bytes).
   - **Missing `000000000000` empty-list guard:** [`proving-ground/src/client_hello.rs:209,227`](../../../../proving-ground/src/client_hello.rs#L209) and `tls-fingerprint.ts:39,45` hash empty string `""` (`e3b0c44298fc`) rather than emitting literal `000000000000` when sorted ciphers or extensions are empty.
   - **Terminology precision:** `ClientHello.resumed` (`client_hello.rs:239`) records a client `pre_shared_key` (`0x0029`) *offer*; confirming accepted resumption requires server-side TLS handshake state. Both `client_hello.rs:234` and `tls-fingerprint.ts:49` strip both `0x0029` and `0x002a` for `ja4_base` (which earlier October prose understated as `pre_shared_key` alone).

---

## 7. Verified Primary Sources & Bibliography

### Standards, RFCs, IETF Datatracker & IANA Registries
1. [RFC 9846: The Transport Layer Security (TLS) Protocol Version 1.3 (2026-07-11)](https://www.rfc-editor.org/rfc/rfc9846.json)
2. [RFC 9847: IANA Registry Updates for TLS and DTLS (2025-12)](https://www.rfc-editor.org/rfc/rfc9847.json)
3. [RFC 9848: Bootstrapping TLS Encrypted ClientHello with DNS Service Bindings (2026-03)](https://www.rfc-editor.org/rfc/rfc9848.json)
4. [RFC 9849: TLS Encrypted Client Hello (2026-03-03)](https://www.rfc-editor.org/rfc/rfc9849.json)
5. [RFC 9881: Internet X.509 PKI — Algorithm Identifiers for ML-DSA (2025-10-29)](https://www.rfc-editor.org/rfc/rfc9881.json)
6. [RFC 10024: Post-Quantum Traditional (PQ/T) Hybrid Key Agreement Mechanisms for TLS 1.3 (2026-08-10)](https://www.rfc-editor.org/rfc/rfc10024.json)
7. [IETF Datatracker: `draft-ietf-tls-mldsa-06` (RFC Editor queue, 2026-11-24)](https://datatracker.ietf.org/doc/draft-ietf-tls-mldsa/)
8. [IETF Datatracker: `draft-ietf-tls-trust-anchor-ids-08` (2026-12-02)](https://datatracker.ietf.org/doc/draft-ietf-tls-trust-anchor-ids/)
9. [IETF Datatracker: `draft-vvv-tls-alps-01` (expired individual draft)](https://datatracker.ietf.org/doc/draft-vvv-tls-alps/)
10. [IANA TLS Supported Groups](https://www.iana.org/assignments/tls-parameters/tls-parameters-8.csv) · [IANA TLS SignatureScheme](https://www.iana.org/assignments/tls-parameters/tls-signaturescheme.csv) · [IANA TLS ExtensionType](https://www.iana.org/assignments/tls-extensiontype-values/tls-extensiontype-values-1.csv) · [IANA QUIC Parameters](https://www.iana.org/assignments/quic/quic.xhtml) · [IANA HTTP/2](https://www.iana.org/assignments/http2-parameters/http2-parameters.xhtml) · [IANA HTTP/3](https://www.iana.org/assignments/http3-parameters/http3-parameters.xhtml)
11. [RFC 9293 (TCP)](https://www.rfc-editor.org/rfc/rfc9293.html) · [RFC 7323 (TCP Extensions)](https://www.rfc-editor.org/rfc/rfc7323) · [RFC 6691 (TCP MSS)](https://www.rfc-editor.org/rfc/rfc6691) · [RFC 6864 (IPv4 ID)](https://www.rfc-editor.org/rfc/rfc6864) · [RFC 2784 (GRE)](https://www.rfc-editor.org/rfc/rfc2784)
12. [RFC 8701 (GREASE)](https://www.rfc-editor.org/rfc/rfc8701.html) · [RFC 8879 (Cert Compression)](https://www.rfc-editor.org/rfc/rfc8879.html) · [RFC 8449 (Record Size Limit)](https://www.rfc-editor.org/rfc/rfc8449.html) · [RFC 9345 (Delegated Credentials)](https://www.rfc-editor.org/rfc/rfc9345.html) · [RFC 6066 (TLS Extensions)](https://www.rfc-editor.org/rfc/rfc6066) · [RFC 9162 (CT v2)](https://www.rfc-editor.org/rfc/rfc9162)
13. [RFC 9000 (QUIC)](https://www.rfc-editor.org/rfc/rfc9000.html) · [RFC 9001 (QUIC-TLS)](https://www.rfc-editor.org/rfc/rfc9001.html) · [RFC 9312 (QUIC Manageability)](https://datatracker.ietf.org/doc/html/rfc9312) · [RFC 9368 / 9369 (QUIC VN / v2)](https://www.rfc-editor.org/rfc/rfc9368) · [RFC 9221 (QUIC Datagrams)](https://www.rfc-editor.org/rfc/rfc9221)
14. [RFC 9110 (HTTP Semantics)](https://www.rfc-editor.org/rfc/rfc9110.html) · [RFC 9113 (HTTP/2)](https://www.rfc-editor.org/rfc/rfc9113.html) · [RFC 7541 (HPACK)](https://www.rfc-editor.org/rfc/rfc7541.html) · [RFC 9114 (HTTP/3)](https://www.rfc-editor.org/rfc/rfc9114.html) · [RFC 9204 (QPACK)](https://www.rfc-editor.org/rfc/rfc9204.html) · [RFC 9218 (Extensible Priorities)](https://www.rfc-editor.org/rfc/rfc9218.html) · [RFC 8942 (Client Hints)](https://www.rfc-editor.org/rfc/rfc8942.html) · [RFC 9460 (SVCB/HTTPS)](https://www.rfc-editor.org/rfc/rfc9460) · [RFC 7838 (Alt-Svc)](https://www.rfc-editor.org/rfc/rfc7838)
15. [W3C Fetch Metadata Request Headers (WD 2026-09-21)](https://www.w3.org/TR/2026/WD-fetch-metadata-20260921/) · [WICG UA Client Hints (2026-10-26)](https://wicg.github.io/ua-client-hints/)

### Fingerprinting Specifications, Reference Implementations, Licensing & Patents
16. [p0f v3 Signature Grammar](https://github.com/p0f/p0f/blob/master/docs/README) · [Salesforce JA3](https://github.com/salesforce/ja3) · [Salesforce JARM](https://github.com/salesforce/jarm) · [WireGuard Protocol](https://www.wireguard.com/protocol/)
17. [FoxIO `JA4.md`](https://github.com/FoxIO-LLC/ja4/blob/main/technical_details/JA4.md) · [`JA4H.md`](https://github.com/FoxIO-LLC/ja4/blob/main/technical_details/JA4H.md) · [Wireshark `packet-ja4.c`](https://github.com/FoxIO-LLC/ja4/blob/main/wireshark/source/packet-ja4.c) · [`ja4plus-mapping.csv`](https://github.com/FoxIO-LLC/ja4/blob/main/ja4plus-mapping.csv) · [PR `#309`](https://github.com/FoxIO-LLC/ja4/pull/309) · [PR `#343`](https://github.com/FoxIO-LLC/ja4/pull/343) · [PR `#344`](https://github.com/FoxIO-LLC/ja4/pull/344) · [Commit `a9fcfd21` (2026-11-17)](https://github.com/FoxIO-LLC/ja4/commit/a9fcfd21)
18. [FoxIO `LICENSE-JA4` (BSD-3-Clause)](https://github.com/FoxIO-LLC/ja4/blob/main/LICENSE-JA4) · [`LICENSE` (FoxIO License 1.1)](https://github.com/FoxIO-LLC/ja4/blob/main/LICENSE) · [`License FAQ.md` (2026-07-21)](https://github.com/FoxIO-LLC/ja4/blob/main/License%20FAQ.md)
19. [EPO Publication Server: **EP 4 721 364 A1** (2026-04-08, Foxio, LLC, `24812046.1`, `PCT/US2024/031319`, `WO 2024/243601`)](https://data.epo.org/publication-server/rest/v1.2/publication-dates/20260408/patents/EP4721364NWA1/document.html) · [US 2024/0396914 A1 *(secondary mirror)*](https://patents.google.com/patent/US20240396914A1/en)
20. [FoxIO JA4T Design (2024-04-23)](https://foxio.io/blog/ja4t-tcp-fingerprinting) · [FoxIO VPN JA4T Study](https://foxio.io/blog/investigating-surfshark-and-nordvpn-with-ja4t)
21. [Akamai: Passive Fingerprinting of HTTP/2 Clients, Black Hat Europe (2017-12-07)](https://www.blackhat.com/docs/eu-17/materials/eu-17-Shuster-Passive-Fingerprinting-Of-HTTP2-Clients-wp.pdf)

### Peer-Reviewed Measurement Studies & Vendor Defenses
22. [Ramesh et al., *CalcuLatency: Leveraging Cross-Layer Network Latency Measurements to Detect Proxy-Enabled Abuse*, USENIX Security 2024](https://www.usenix.org/system/files/usenixsecurity24-ramesh.pdf)
23. [*Beyond RTT: An Adversarially Robust Two-Tiered Approach For Residential Proxy Detection*, NDSS 2026](https://www.ndss-symposium.org/wp-content/uploads/2026-f2086-paper.pdf)
24. [Kempf et al., *A QUIC Look Back: Longitudinal Internet-Scale Deployment and Transport Parameter Evolution*, ACM IMC 2026 (2026-10-12)](https://portal.fis.tum.de/en/publications/a-quic-look-back-longitudinal-internet-scale-deployment-and-trans/)
25. [Cloudflare Signals Intelligence Docs (2026-08-26)](https://developers.cloudflare.com/bots/additional-configurations/ja3-ja4-fingerprint/signals-intelligence/) · [Adaptive Intelligence Changelog (2026-08-31)](https://developers.cloudflare.com/changelog/post/2026-08-31-adaptive-intelligence/) · [Bot ML Models Reference](https://developers.cloudflare.com/bots/reference/machine-learning-models/) · [Residential Proxy ML v8 (2024-06-24)](https://blog.cloudflare.com/residential-proxy-bot-detection-using-machine-learning/) · [Per-Customer Bot Defenses (2025-09-23)](https://blog.cloudflare.com/per-customer-bot-defenses/)
26. [Akamai TechDocs: Bot Manager Detection Methods](https://techdocs.akamai.com/cloud-security/docs/detection-methods) · [Fastly: Chrome TLS Extension Permutation in the Wild (2023-02-08)](https://www.fastly.com/blog/a-first-look-at-chromes-tls-clienthello-permutation-in-the-wild)

### Browsers, Crypto Engines & OSS Impersonation Stacks
27. [ChromiumDash Stable Releases (Win/Linux)](https://chromiumdash.appspot.com/fetch_releases?channel=Stable&platform=Windows&num=2) · [Google VersionHistory API](https://versionhistory.googleapis.com/v1/chrome/platforms/linux/channels/stable/versions) · [Chrome for Testing JSON](https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions.json) · [Mozilla Product Details JSON](https://product-details.mozilla.org/1.0/firefox_versions.json) · [Go Downloads JSON](https://go.dev/dl/?mode=json)
28. [Google Security Blog: *Keeping HTTPS Connections Safe in Chrome* (2026-12-03)](https://blog.google/security/keeping-https-connections-safe-in-chrome/) · [Mozilla Blog: *Accelerating our post-quantum transition* (2026-12-03)](https://blog.mozilla.org/en/mozilla/post-quantum-transition/) · [Apple Platform Security: TLS Security](https://support.apple.com/guide/security/tls-security-sec100a75d12/web)
29. [BoringSSL `tls1.h`](https://raw.githubusercontent.com/google/boringssl/main/include/openssl/tls1.h) · [BoringSSL `3c6ffab1` (`0x12e0`)](https://boringssl.googlesource.com/boringssl/+/3c6ffab1743dc0d1f1d43f91e6084be627ca1995%5E%21/) · [Chromium `spdy_http_utils.cc` (158.0.8127.107)](https://raw.githubusercontent.com/chromium/chromium/158.0.8127.107/net/spdy/spdy_http_utils.cc) · [Chromium `http_request_headers.cc`](https://raw.githubusercontent.com/chromium/chromium/main/net/http/http_request_headers.cc) · [Firefox `Http2Compression.cpp` (162.0)](https://raw.githubusercontent.com/mozilla-firefox/firefox/FIREFOX_162_0_RELEASE/netwerk/protocol/http/Http2Compression.cpp)
30. [OpenSSL Releases (`4.1.1`/`4.0.4`/`3.5.10`)](https://github.com/openssl/openssl/releases) · [`rustls` `v0.23.48`](https://github.com/rustls/rustls/releases) · [`mozilla/neqo` `v0.37.0`](https://github.com/mozilla/neqo/releases/tag/v0.37.0) · [`cloudflare/boring` `v5.6.1`](https://github.com/cloudflare/boring/releases/tag/v5.6.1)
31. [`0x676e67/btls` (`v0.5.6` & `main`)](https://github.com/0x676e67/btls) · [`0x676e67/wreq` (`v0.16.5`)](https://github.com/0x676e67/wreq/releases) · [`0x676e67/wreq-util` (`v0.2.1` & `main` `chrome/tls.rs`)](https://github.com/0x676e67/wreq-util/blob/main/src/emulate/profile/chrome/tls.rs)
32. [`apify/impit` `js-0.14.10` & `chrome.rs`](https://github.com/apify/impit/releases/tag/js-0.14.10) · [`lexiforest/curl-impersonate` `v2.4.2` & `patches/curl.patch`](https://github.com/lexiforest/curl-impersonate/releases/tag/v2.4.2) · [`bogdanfinn/tls-client` `v1.18.1`](https://github.com/bogdanfinn/tls-client/releases/tag/v1.18.1) · [`refraction-networking/utls` `v1.8.2`](https://github.com/refraction-networking/utls/releases) · [`apify/got-scraping` `v4.2.1`](https://github.com/apify/got-scraping/releases)

### Goodfetch Repository Sources Audited (`HEAD 8422b1fd6a` / `origin/main 0968803a4f`)
33. [ADR 0021](../../../../docs/adr/0021-standard-access-by-default-and-escalation-by-new-session.md) · [ADR 0035](../../../../docs/adr/0035-stealth-is-a-settable-catalog-led-by-a-goodfetch-built-chromium.md) · [ADR 0042](../../../../docs/adr/0042-certificate-exceptions-per-domain-pinned-and-relayed-to-browsers.md) · [ADR 0074](../../../../docs/adr/0074-the-goodfetch-chromium-is-gated-where-it-is-built-against-a-control-build-of-the-same-revision.md) · [ADR 0124](../../../../docs/adr/0124-collies-tls-relay-links-wreqs-boringssl-but-not-wreq-and-forwards-the-browsers-own-http2.md) · [ADR 0150](../../../../docs/adr/0150-the-token-service-and-sensor-data-adapters-join-the-private-component-the-wording-list-grows-and-the-framework-takes-no-solving-logic.md) · [`wording.toml`](../../../../wording.toml)
34. [`proving-ground/src/client_hello.rs`](../../../../proving-ground/src/client_hello.rs) · [`proving-ground/src/crawl/rungs.rs`](../../../../proving-ground/src/crawl/rungs.rs) · [`proving-ground/src/access/consistency.rs`](../../../../proving-ground/src/access/consistency.rs) · [`proving-ground/README.md`](../../../../proving-ground/README.md)
35. [`crates/goodfetch-page/src/egress_relay/client_hello.rs`](../../../../crates/goodfetch-page/src/egress_relay/client_hello.rs) · [`terminate.rs`](../../../../crates/goodfetch-page/src/egress_relay/terminate.rs) · [`crates/goodfetch-collie/src/pins.json`](../../../../crates/goodfetch-collie/src/pins.json) · [`relay_fingerprint.rs`](../../../../crates/goodfetch-collie/tests/it/relay_fingerprint.rs) · [`http_profile.rs`](../../../../crates/foxhound/goodfetch-fetch-tier/src/http_profile.rs) · [`fingerprint.rs`](../../../../crates/foxhound/goodfetch-fetch-tier/tests/it/fingerprint.rs) · GitHub Issue `#1624` (state: `OPEN`)
36. [`tls-fingerprint.ts`](../../../lab/fixtures/tls-fingerprint.ts) · [`tls-fingerprint-2026-10-08.md`](../../../lab/reports/tls-fingerprint-2026-10-08.md) · [`identity-2026-10-08.md`](../../../lab/reports/identity-2026-10-08.md) · [`http-transport-2026-10-09.md`](../../../lab/reports/http-transport-2026-10-09.md)

---

## Dual-Model Cross-Audit & Reconciliation Log

This canonical chapter synthesizes two independent blind research arms (Arm A and Arm B) audited against live primary sources and the local Goodfetch repository on `2026-12-08`.

### (a) High-Confidence Consensus Areas

Both blind arms independently converged on:
- **Core 2026 TLS RFC ratifications:** RFC 9846 (TLS 1.3bis, Jul 2026), RFC 9849 (ECH `0xfe0d`, Mar 2026), RFC 10024 (Hybrid ECDHE–ML-KEM `0x11ec`, Aug 2026, obsoleting `0x6399`), `draft-ietf-tls-mldsa-06` (`0x0904`–`0x0906` in RFC Editor queue), `draft-ietf-tls-trust-anchor-ids-08` (`2026-12-02`), ALPS `17513` -> `17613` transition, and BoringSSL `TLSEXT_TYPE_server_padding` (`0x12e0` / `4832`).
- **JA3 -> JA4 mechanics & GREASE pitfalls:** Exact `JA4` construction (`a_b_c`), Chrome Jan 20, 2023 extension-permutation collapse of JA3, RFC 8701's 16 exact values, the Oct 8 Goodfetch lab `signature_algorithms` GREASE diagnosis, and the over-broad `(value & 0x0f0f) == 0x0a0a` defect in `proving-ground/src/client_hello.rs:87`.
- **Universal `X25519MLKEM768` library adoption:** Chrome, Firefox (`162.0`), Safari (iOS/macOS 26+ TCP TLS), Go `1.24+`/`1.26+`, `rustls` (`aws-lc-rs`), and OpenSSL (`3.5+`/`4.x`) all default to hybrid PQ key exchange, eliminating `0x11ec` presence as a standalone browser tell.
- **HTTP/2 & HTTP/1.1 framing:** Akamai 4-part HTTP/2 format, RFC 9218 `Priority: u=0, i` & `SETTINGS_NO_RFC7540_PRIORITIES`, Chromium (`m,a,s,p`) vs. Firefox (`m,p,a,s`) pseudo-header orders, Chromium's HTTPS/localhost-gated `Accept-Encoding` (`gzip, deflate, br, zstd` vs. `gzip, deflate` over remote HTTP), and Cloudflare's 10 documented `cf.bot_management.ja4_signals` fields.
- **FoxIO licensing split & Goodfetch `#1624` state:** JA4 is BSD-3-Clause while JA4+ methods fall under FoxIO License 1.1; Goodfetch's three `rungs.rs` `ja4_base` fixture values (`t13d1517h2_..._cb7bf5808d99`, `t13d1518h2_..._4980c97edce0`, `t13d1517h2_..._dcad5a053991`), pinned `btls 0.5.6`, and open issue `#1624` acceptance criteria.

### (b) Discrepancies & Conflicts Resolved via Live Verification

| # | Topic | Arm A Position | Arm B Position | Live-Verified Resolution (`2026-12-08`) |
|---|---|---|---|---|
| **1** | **Chrome Stable version** | Reported `159.0.8154.59` as universal Stable (from Windows `chromiumdash`). | Reported Linux Stable & CfT `158.0.8127.107`, Win/Mac Early Stable `159.0.8154.58/.59`, scheduled broad Dec 8. | **Both reflected different live platform feeds.** Live queries confirmed Windows `win64` Stable = `159.0.8154.59` while Linux Stable and Chrome for Testing (`12:18:37Z`) = `158.0.8127.107`. Adopted platform- and cohort-qualified reporting. |
| **2** | **Cloudflare Bot ML evolution** | Described Cloudflare as "ML model v8+" (2024) + Sep 2025 heuristics, marking post-v8 model updates undisclosed. | Documented **v9** as the final fixed model and **Adaptive Intelligence (`2026-08-31`)** replacing numbered models for auto-updating Enterprise zones. | **Arm B confirmed live** via Cloudflare changelog/docs. Superseded "v8+" framing with v8 -> v9 -> Adaptive Intelligence (`2026-08-31`). |
| **3** | **FoxIO `JA4L` collector & `python/ja4.py`** | Derived `JA4L` + `JA4L_delta` from Wireshark `packet-ja4.c` (with Nov 2026 IPv6 & `#343` fixes). | Cited `FoxIO-LLC/ja4/blob/main/python/ja4.py` as live on `2026-12-08` (2-field time/TTL pairs) alongside slide deck pp. 113–114. | **Live GitHub check resolved both:** FoxIO commit `a9fcfd21` (`2026-11-17`, *`fix(unification): remove rust and python implementation`*) deleted `python/ja4.py` and the Rust collector from `main`. Active reference is `packet-ja4.c` (Arm A), while Arm B's warning on cross-collector schema drift is validated and retained. |
| **4** | **FoxIO JA4+ patent records** | Listed patent application numbers as unverified in Section 8. | Cited EPO **EP 4 721 364 A1** (`2026-04-08`, `24812046.1`, `PCT/US2024/031319`, `WO 2024/243601`) and mirror `US 2024/0396914 A1`. | **Arm B confirmed live** against `data.epo.org` (`HTTP 200`), closing Arm A's open gap while keeping grant/claim-scope prosecution status explicitly open. |
| **5** | **Safari 26/27 wire profile & `m,s,a,p`** | Reported Safari 26/27 `m,s,a,p` (shifted from Safari 17's `m,s,p,a`), H2/H3 `SETTINGS`, `X25519MLKEM768` TCP-only, no ECH GREASE from `curl-impersonate v2.4.2`. | Reported only Akamai's Safari 10.1 (`m,s,p,a`) and Apple's iOS/iPadOS 26+ `X25519MLKEM768` docs, marking current Safari wire order unverified. | **Live inspection of `curl-impersonate/patches/curl.patch`** confirmed every `safari270` wire field verbatim. Reconciled by tagging all `safari270` values explicitly as *third-party wire captures* alongside Apple's first-party API docs. |
| **6** | **`wreq-util` Chrome profile lag** | Stated `wreq-util` (`v0.2.1`) "remains frozen at `Chrome149`", 10 majors behind Chrome 159. | Audited Goodfetch's `Cargo.lock` (`btls 0.5.6`) without profiling `wreq-util` upstream. | **Live check overturned "frozen" framing:** Released `wreq-util@v0.2.1` stops at `Chrome149`, **but `wreq-util@main` (`2026-12-04`) already implements `Chrome150`–`Chrome157`** with ML-DSA, dynamic sigalg GREASE, and `chromium-roots`-backed `0xca34`! |
| **7** | **Chrome March 15, 2027 P-256 CA policy & Mozilla Dec 3 post** | Saw secondary German reporting on March 15, 2027 P-256 CA policy and marked it unverified. | Verified primary Dec 3, 2026 Google & Mozilla announcements and warned not to conflate 2027 CA trust with Dec 2026 ClientHello groups. | **Arm B confirmed live** via primary Google (`blog.google`) and Mozilla (`blog.mozilla.org`) posts, closing Arm A's open gap and preserving the CA-trust vs. key-exchange boundary. |
| **8** | **Goodfetch codebase audit scope** | Caught `proving-ground/src/client_hello.rs` GREASE/ALPN/empty-list bugs vs. `egress_relay/client_hello.rs:423` + `btls@main` `427ec40c`. | Caught the same over-broad GREASE bug in `rnd/lab/fixtures/tls-fingerprint.ts:4`, `resumed` = PSK *offer* semantics, and ADR 0035/0074/0124 Oct 26 ALPS notes. | **All verified locally**, plus reconciled the unsendable-extension asymmetry between Collie's relay (`relay_fingerprint.rs`, mirrors `0xca34`) and Foxhound's `wreq` fetch tier (`fingerprint.rs`, `Chrome149`, lacks `0xca34`). |
| **9** | **MSS tunnel attribution & latency heuristics** | Presented concrete MSS-to-VPN/tunnel tables and `JA4L_delta ≈ 15.0` examples. | Emphasized MSS is a non-unique link constraint and cited *CalcuLatency* (2/210 FP) and *Beyond RTT* (recall 99% -> 8%). | **Reconciled via live verification of both papers:** retained exact RFC 6691 / WireGuard / GRE arithmetic framed explicitly as *non-unique constraints*, paired with empirical USENIX '24 and NDSS '26 bounds. |

### (c) Unique Verified Findings Integrated

- **From Arm A (verified live):** Full Dec 2026 OSS impersonation ecosystem matrix (`apify/impit` `js-0.14.10` `2026-12-08` HTTP/2 fix + process-wide env-var caveat, `lexiforest/curl-impersonate` `v2.4.2` `2026-12-07` QUIC TP & `0x3128="ORIG"`, `bogdanfinn/tls-client` `v1.18.1`, `cloudflare/boring` `v5.6.1`, `rustls` `0.23.48`, `OpenSSL` `4.1.1` ECH HRR fix, `mozilla/neqo` `v0.37.0`, `Go` `1.27.4`); `btls@main` BoringSSL bump to `427ec40c` (`2026-09-29`, verified to contain ML-DSA, `0xca34`, and `0x12e0`); IANA temporary `0xca34` registration date (`2026-11-18`); Chrome 155+ `image/jxl` in `Accept`; FoxIO PRs `#343`/`#344` & `dccfdd6e`; `proving-ground/src/client_hello.rs` non-alphanumeric ALPN and `000000000000` empty-list deviations.
- **From Arm B (verified live):** Cloudflare **Adaptive Intelligence (`2026-08-31`)** & **v9** retirement; EPO patent **EP 4 721 364 A1** (`2026-04-08`); USENIX Security 2024 *CalcuLatency*, NDSS 2026 *Beyond RTT* (99% -> 8% adversarial recall drop), and ACM IMC 2026 *A QUIC Look Back* (22 server libraries); RFC 9848 & RFC 9881; RFC 10024 reversed `X25519MLKEM768` wire concatenation order (1,184-byte ML-KEM first + 32-byte X25519 second; server 1,120 bytes); FoxIO Rust JA4H PR `#309` (`2026-08-27`); Google & Mozilla `2026-12-03` PQ announcements; over-broad GREASE bug in `rnd/lab/fixtures/tls-fingerprint.ts:4`; ADR 0035/0074/0124 Oct 26 ALPS empty-payload & 64-session cache notes; owned-origin measurement & classifier evaluation methodology.
- **New live discoveries made during cross-audit synthesis:**
  1. `FoxIO-LLC/ja4` commit `a9fcfd21` (`2026-11-17`) removed both Python and Rust reference implementations from `main`.
  2. `0x676e67/wreq-util@main` already implements `Chrome150`–`Chrome157` with `mldsa44/65/87`, dynamic sigalg GREASE (`.grease_sigalgs_enabled(true)`), and `chromium-roots`-backed `0xca34`—documenting Chrome 152/153 salted-hash-set shuffling vs. Chrome 154+ deterministic sorting.
  3. `apify/impit`'s deliberate omission of Chrome's 15 shipped intermediate Trust Anchor IDs is a certificate-chain verification safeguard rather than an oversight.
  4. Goodfetch's exact `0xca34` asymmetry between Collie's egress relay (`relay_fingerprint.rs`) and Foxhound's `wreq` fetch tier (`goodfetch-fetch-tier/tests/it/fingerprint.rs`), plus duplicate `0x4469`/`17_513` in `egress_relay/terminate.rs:855-856`.

### (d) Remaining Open & Unverified Items

1. **Chrome 158 / 159 wire delta beyond Chrome 157:** Publicly audited captures (`impit` `chrome_157` from `157.0.8103.51`) confirm identical TLS/H2 framing across Chrome 155–157; whether Chrome `158.0.8127.107` or `159.0.8154.59` enabled `0x12e0` (`TLSEXT_TYPE_server_padding`) outside field trials, altered the 28-entry `0xca34` list, or enabled RFC `tls_flags` (`62`) requires a fresh local Proving Ground capture.
2. **Firefox 161–162 live pcap & Neqo transport constants:** Captures up to Firefox 160 (`curl-impersonate v2.4.2`) omit ML-DSA; Firefox `162.0` live pcap and direct dump of `mozilla/neqo` `v0.37.0` default flow-control parameters remain open.
3. **Safari 27.2 QUIC post-quantum adoption:** `curl-impersonate v2.4.2` (`safari270`) uses `X25519MLKEM768` on TCP TLS and classical curves on HTTP/3; whether Safari 27.2 enabled `X25519MLKEM768` inside QUIC Initial packets is unverified against Apple's closed-source `Network.framework`.
4. **FoxIO patent prosecution & grant status:** EPO publication **EP 4 721 364 A1** confirms filing and disclosure; current examination events, grant/rejection status, and per-method claim enforceability require live access to official patent registers (EPO Register timed out and USPTO Patent Center returned HTTP 403 during audit).
5. **Undisclosed WAF weights & HTTP/2-only penalty:** Neither Cloudflare (Adaptive Intelligence / `detection_ids`) nor Akamai publishes production feature weights or transferable false-positive rates, and no peer-reviewed public measurement as of December 2026 isolates the standalone bot-score penalty of **HTTP/2-only (zero HTTP/3)** sessions versus mixed H2/H3 traffic.

---

[← Wiki Index](README.md) | [← Domain 01](01-standards-bot-auth-governance.md) | [Domain 03 →](03-browser-fingerprinting-consistency.md)
