[← Wiki Index](../index.md) | [Previous: Mobile, Desktop & Games](./mobile-desktop-games.md) | [Next: Databases, Storage & Data](./databases-storage-data.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

# Backend APIs, Load Generation, Serverless, Service Meshes & Distributed Systems

> **Quick Navigation & Key Takeaways**
> - **`TechEmpower/FrameworkBenchmarks` Sunset (`2026-03-24`):** TFB was officially sunset and archived on GitHub (Issue `#10932`); treat published rounds strictly as historical snapshots and run realistic TLS/auth/DB open-loop benchmarks + the `13` single-variable framework probes in §1.
> - **Source-Line `wrk2` & `17`-Tool Load Generator Truth:** At pinned `giltene/wrk2@44a94c17` (`src/wrk.c`), **both** primary and `-U` histograms call non-monotonic `gettimeofday()`, anchor to intended vs actual *batch* start, record every eligible pipelined response by default vs final response only with `-B`, and decouple histogram sample count from `complete` across `calibrate()` reset and `stop_at` exit (`"Samples ≠ Completions"`). Always verify generator headroom against a trivial responder and enforce the fail-closed Generator Health Tuple.
> - **Critical Rate-Scope & Clock Traps:** `Nighthawk --rps` and `hey -q` are **per-worker** (`N × rate`); `h2load --rps` is **per-client** (`-n` becomes per-client with timing scripts); `oha v1.17.0 --latency-correction` starts at pacer wake/enqueue (misses late pacer wake); `Artillery` `http.response_time` is **TTFB** (use `http.total`); `Vegeta` lacks native CO correction; `NBomber` uses **`NBomber License Agreement 3.2`** (commercial for orgs).
> - **Distributed & Quorum Math:** Never cite symmetric `2`-of-`3` (`8.12 ms`) as leader-mandatory Raft `p99` (`80.96 → 115.00 ms` for `N=3`; `80.49 → 83.24 ms` for `N=5`), note `jepsen-io/jepsen` is **`EPL-1.0`** (`antithesis/` only is `EPL-2.0 OR GPL-2.0-or-later`), and never treat `turmoil` DST virtual time as hardware performance.
> - **Sections:** [§1 Backend APIs, 13 Probes & Protocols](#1-backend-api-rpc-frameworks--protocols) · [§2 Serverless & Edge](#2-serverless--edge-computing-w9-m03-w9-a09-w9-p14) · [§3 Load Generation, wrk2 & TIME_WAIT](#3-load-generation-17-tool-classification-wrk2-mechanics--time_wait-math) · [§4 Service Mesh Tax](#4-service-mesh-data-plane-tax-w9-m12-w9-p08-w9-a10) · [§5 Consensus & Raft Quorums](#5-consensus--raft-quorum-tail-latency-w9-m13-w9-p05-w9-f03-v3-cd04) · [§6 Chaos & DST](#6-chaos-engineering-fault-injection--deterministic-simulation-testing-dst) · [§7 Tool Support Matrix](#7-backend-load--resilience-tool-support-matrix)

Backend performance metrology decomposes end-to-end service latency across application frameworks, wire protocols, load-generator arrival mechanics, serverless/edge billing models, service-mesh data planes, consensus quorums, and chaos/simulation testing. Always specify whether the customer unit is a request, session, WebSocket message, queue job, or fan-out parent—a healthy server-span histogram can coexist with a client failing to start requests on schedule.

---

## 1. Backend API, RPC Frameworks & Protocols

### Six-Ecosystem Framework Matrix (`W9 §8.1`)

| Ecosystem | Canonical Frameworks | Architectural Strengths | Dominant Performance Pitfalls to Measure |
| :--- | :--- | :--- | :--- |
| **Rust** | `Axum` (`Tokio`/`Hyper`), `Actix-web` (thread-per-core `!Send`) | Zero GC, predictable `p99.9`, low RSS, zero-copy `bytes::Bytes`, `tower` backpressure | Sync I/O or CPU work blocking Tokio workers (use `spawn_blocking` / dedicated pool); mutex held across `.await`; unbatched `serde_json` allocs; hot-shard skew on thread-per-core ([Systems Languages](../06-languages/systems.md)). |
| **Node / TS** | `Fastify`, `Hono` (Web Standards/Edge), `Express` | Non-blocking I/O, schema-compiled JSON (`fast-json-stringify` in Fastify), portable edge routing | Event-loop blocking (`ELU = 1.0` at `0%` CPU on sync I/O, [Dynamic & Scripting](../06-languages/dynamic-scripting.md)); Express regex route chains; megamorphic JSON object shapes. |
| **Python** | `FastAPI` + `Uvicorn`/`Granian`, `Litestar`, `Django` | **`Granian`** (`BSD-3-Clause`, Rust ASGI/RSGI/WSGI) removes pure-Python HTTP parser tax; Pydantic v2 Rust core | Sync `def` endpoints in FastAPI exhausting `40`-thread `anyio` pool; GIL contention under CPU serialization; Django ORM lazy N+1; `uvicorn --workers` `fork()` CoW RAM blowup. |
| **Go** | `net/http` (`1.22+` stdlib mux), `Gin`, `Fiber` (`fasthttp`) | Low-latency goroutine netpoller, zero-alloc stdlib routing, fast TLS/gRPC | `Fiber`/`fasthttp` buffer reuse causes data races if slices escape handlers and lacks native HTTP/2; `GOMEMLIMIT` `50%` GC CPU thrash cliff ([Managed, JIT & GC](../06-languages/managed-jit-gc.md)). |
| **JVM** | `Spring Boot` (Tomcat/Netty WebFlux), `Quarkus` (Vert.x/GraalVM), `Netty` | Peak C2 JIT throughput, non-blocking epoll/`io_uring`, Quarkus build-time DI & Native Image cold start | Bimodal JIT warmup (`Krun`); Java 21–24 Virtual Thread carrier pinning (fixed for `synchronized` in JEP 491, still watch JNI); Hibernate N+1 & reflection proxies. |
| **.NET** | `ASP.NET Core` / `Kestrel` | Dynamic PGO, `Span<T>`/`PipeReader` zero-alloc HTTP/1–3 parsing, Server GC / `DATAS` | Sync-over-async `.Result`/`.Wait()` ThreadPool starvation; EF Core change tracking on read-only queries (use `AsNoTracking()`); LOH fragmentation. |

### `13` Single-Variable Framework Diagnostic Probes (`evidence/framework-probes.json`)

For any cross-framework comparison, match request schema, response bytes, TLS, middleware, store, worker/quota layout, and connection policy; separate pure routing, serialization, store hit/miss, and full-transaction fixtures (only the full fixture supports a product claim). Run these single-variable isolation probes to localize the first accumulating queue:

| Framework | Single-Variable Isolation Experiment | Primary Reference |
| :--- | :--- | :--- |
| **Axum** | Hold middleware order, route matching, concurrency, and Tower service readiness constant. Place one queue timer before admission and another around the handler; verify body validation and downstream call counts under overload. | `docs.rs/axum/latest/axum/middleware/` |
| **Actix Web** | Record worker count, worker-local state, and blocking pool settings. Sweep one slow handler alongside a fast route and compare per-worker wait against process-wide CPU. | `docs.rs/actix-web/latest/actix_web/struct.HttpServer.html` |
| **Fastify** | Separate startup schema compilation from repeated request validation/serialization using identical input schema, response bytes, and rejection behavior in both arms. | `fastify.dev/docs/latest/Reference/Validation-and-Serialization/` |
| **Hono** | Fix runtime, router implementation, route-set size, and match distribution. Measure first route registration/match separately from repeated matches before adding middleware and transfer. | `hono.dev/docs/concepts/routers` |
| **Express** | Match production config, logging, and worker/process count. Compare sync vs async paths via per-route wall time, `ELU`, CPU profile, and error rate under identical arrivals. | `expressjs.com/en/advanced/best-practice-performance/` |
| **FastAPI** | Measure a blocking dependency inside an `async def` route separately from explicit thread-pool dispatch; track event-loop lag, pool queue, and verified response distribution together. | `fastapi.tiangolo.com/async/` |
| **Django** | Record ASGI vs WSGI, sync/async middleware adaptation, and DB access mode. Match query counts and transaction boundaries before attributing gaps to router overhead. | `docs.djangoproject.com/en/dev/topics/async/` |
| **Gin** | Route-matching tests require identical route trees and param extraction. Published router microbenchmarks exclude JSON codecs, auth, pool wait, and DB calls—measure those separately. | `gin-gonic.com/en/docs/benchmarks/` |
| **Fiber** | Record prefork/worker layout and buffer ownership semantics under the exact version; measure retained buffers, copies, and process-tree memory at matched concurrency and body size. | `docs.gofiber.io/guide/faster-fiber/` |
| **Spring Boot** | Pair HTTP request observations (bounded route tags) with downstream timers to separate JVM warmup, connector queue, controller execution, and datasource pool wait. | `docs.spring.io/spring-boot/reference/actuator/metrics.html` |
| **Quarkus** | Evaluate JVM and native-image builds separately: define startup as a client-visible response, record process-tree memory after identical requests, then compare warmed throughput. | `quarkus.io/guides/performance-measure` |
| **ASP.NET Core** | Pair request duration and verified completion rate with `ThreadPool` queue length, worker count, and traces—blocking calls at peak arrivals grow queues despite nominal CPU headroom. | `learn.microsoft.com/en-us/dotnet/core/diagnostics/debug-threadpool-starvation` |
| **Deno Deploy** | Tag observations with region and deployment revision, correlate function logs/traces with client timings, and keep first-request cold cohorts separate from subsequent invocations. | `docs.deno.com/deploy/reference/observability/` |

### Wire Protocols (`REST` / `gRPC` / `GraphQL` / `WebSockets` / `SSE`)

- **REST (`HTTP/1.1`–`3`) & PQC TLS (`RFC 10024`):** HTTP/3 (`QUIC`) outperforms HTTP/2 under packet loss and mobile handoffs (`0-RTT`, no TCP HOL), yet can lose by up to **`45.2%`** on clean fast low-loss LANs due to userspace UDP/crypto CPU overhead without GSO/GRO (`W2-A11`). Under hybrid post-quantum TLS 1.3 **`X25519MLKEM768`** (`RFC 10024`, Aug 2026; wire order **`ML-KEM-768 || X25519`**, client key share = **`1,216 B`**, server = **`1,120 B`**), `ClientHello` expands across `2` TCP segments or `2` QUIC Initial UDP datagrams: under `RFC 9000 §8.1` (`3×` anti-amplification), a `1,200 B` Initial grants a `3,600 B` server send budget (receiving a 2-packet `~2,400 B` Initial actually *expands* the budget to `~7,200 B`; the `+1 RTT` stall fires when one packet of the 2-packet Initial is lost/reordered or when the server's first flight + cert chain exceeds `3,600 B` against a single `1,200 B` Initial, `V3-CD10`). Always test HTTP/2 vs HTTP/3 with `X25519MLKEM768` over `tc netem` WAN RTT.
- **`gRPC` / `Protobuf` / `ConnectRPC`:** gRPC mandates HTTP/2, so L4 load balancers pin long-lived connections to one backend pod; enforce L7/client-side balancing (`round_robin` / Envoy xDS) and `max_connection_age`. Vary RPC type (unary vs streaming), deadlines, stream count, and flow control explicitly. `ConnectRPC` speaks HTTP/1.1, HTTP/2, and HTTP/3 with native JSON/Protobuf parity without an Envoy gRPC-Web proxy.
- **`GraphQL` N+1 & Query-Depth DoS (`W9-M04`, `W9-A03`, `W9-F01`):** Naive per-field resolvers issue `1 + N` sequential DB queries: for $N = 50$ parent rows (`T_app = 2.0 ms`, `T_q = 0.4 ms`, `delta_q = 0.02 ms`, `T_ser = 0.02 ms`), intra-AZ VPC RTT (`0.6 ms`) inflates latency **`9.0×`** (**`54.0 ms`** vs `6.0 ms`, `A_query = 25.5×`, `56.7%` pure idle TCP transit), and cross-AZ RTT (`2.0 ms`) inflates latency **`14.25×`** (**`125.4 ms`** vs `8.8 ms`). Pair `DataLoader` sibling batching (noting per-request cache sensitivity to repeated keys) and Persisted Queries with strict **max query depth**, **static complexity cost budgets**, and pagination caps (`DataLoader` alone does NOT stop circular `User -> Friends -> User` depth DoS).
- **`WebSockets` / `SSE` (`W9-M11`, `W9-A12`):** Browser `EventSource` (`SSE`) lacks a programmatic backpressure API (`WebSocket.bufferedAmount` analog) and is capped at **`6` concurrent connections per origin under HTTP/1.1** (starving `LCP` subresource fetches — mandate HTTP/2 or HTTP/3). Measure first meaningful event, inter-event gaps, queued bytes at slow receivers, disconnects, and reconnect storms (`Last-Event-ID`). On high-frequency fan-out servers, inject `5%–10%` bandwidth-throttled/stalled clients (`Toxiproxy`, `W9-T22`) during soak tests to catch **slow-consumer OOM** and head-of-line broadcast blocking; bound per-connection outbound queues with drop-oldest/coalesce/disconnect policies.

### `TechEmpower/FrameworkBenchmarks` Sunset (`2026-03-24`), Differential Attribution & `LuaJIT` Aborts

- **`TechEmpower/FrameworkBenchmarks` Sunset & Gaming Critique (`W9-A01`, `X3-03`):** **The `TechEmpower/FrameworkBenchmarks` repository was officially sunset and archived on `2026-03-24`** (`github.com/TechEmpower/FrameworkBenchmarks/issues/10932`, *"Sunsetting the TechEmpower Framework Benchmarks"*). Treat all published rounds strictly as **historical snapshots**. Moreover, TFB's headline `Plaintext` rank relied on deprecated HTTP/1.1 pipelining, hardcoded `Date`/`Content-Length` byte arrays, pre-serialized JSON buffers, and zero TLS/auth/middleware/backpressure under closed-loop `wg/wrk`. Never choose a production framework from historical TFB `Plaintext` rankings; evaluate current software on a realistic slice (TLS 1.3, structured parse/serialize, auth, pooled DB, bounded queues) under open-loop `Nighthawk`/`Hyperfoil` at `70%–85%` CPU.
- **3-Step Differential Attribution Protocol (`V2 W9-Q4`):** Before blaming a web framework: (1) measure bare-framework echo/JSON throughput with zero business logic (establishes routing/codec floor); (2) attach runtime saturation probes (`Tokio` `worker_total_busy_duration`/`worker_park_count`, JVM `jdk.VirtualThreadPinned`, Go `GOMEMLIMIT` GC CPU %, Node `ELU`, Python GIL hold %); (3) run causal/on-CPU/off-CPU profiling (`BCOZ`/`perf`/`async-profiler`/`Tachyon`). If runtime saturation exceeds `70%` while CPU is `< 50%`, the bottleneck is runtime scheduling, blocking, or GC — not framework routing.
- **Proxy Script Footgun (`LuaJIT` Trace-Abort Cliff, `V2 §6.7`):** In NGINX/OpenResty, Kong, Envoy Lua filters, and Valkey scripting, hitting a single **NYI (Not Yet Implemented)** opcode or C-API boundary (`pairs()`, string pattern matching, `maxtrace` exhaustion) aborts JIT compilation and triggers a **`10×–50×` interpreter fallback cliff**. Audit with `jit.v` / `jit.dump` / `perf` flamegraphs before blaming network I/O.

---

## 2. Serverless & Edge Computing (`W9-M03`, `W9-A09`, `W9-P14`)

| Platform & Billing Model | Cold Start / Isolation Mechanics | Key `2025–2026` Performance & FinOps Rule |
| :--- | :--- | :--- |
| **AWS Lambda** (`Wall-time GB-s` billing) | Firecracker microVM + lazy on-demand container chunk loading (`ATC '23`, `W9-P14`); **SnapStart** (`Restore Duration`) & Provisioned Concurrency | **Effective `2025-08-01`, AWS standardized `INIT` phase billing across ALL managed ZIP and container runtimes.** Amortized request cost is $\$/\text{req} = P_{\text{GB-s}} \cdot M_{\text{GB}} \cdot (t_{\text{exec}} + t_{\text{INIT}} / N_{\text{warm\_reuse}}) + P_{\text{inv}}$. Under SnapStart, refresh frozen TLS sockets, timestamps, and PRNG state in `after-restore` hooks. |
| **Cloudflare Workers (`workerd`) & Deno Deploy** (`Active CPU-ms` billing) | Sub-ms V8 isolates; Workers cap **`10 ms` Free / up to `300 s` Paid `cpu_ms`**, excluding async I/O wait | Immune to downstream I/O wait billing (superior `$/goodput` for I/O-heavy proxies), **but** edge SSR loses `TTFB` if it issues $K_{\text{seq}}$ sequential queries to a distant origin DB ([Frontend Web](./frontend-web.md)). Provider CPU duration and caller wall latency are distinct clocks. Pre-instantiate Wasm modules outside request `CPU-ms` budgets. |

Benchmark serverless workloads under step-concurrency burst scaling (forcing fresh microVM/isolate allocations) and partition **cold**, **warm**, **resumed**, and **error-reinitialized** cohorts separately by region/PoP alongside `CPU-ms`, `Wall-ms`, and `$/1M verified reqs`.

---

## 3. Load Generation: 17-Tool Classification, `wrk2` Mechanics & `TIME_WAIT` Math

### 3-Mode Load Generation Decision Contract (`V2 §3.4`)

- **Open-Loop (or Partially-Open with client abandonment):** Mandatory for public APIs, microservices, gateways, caches, queues, and LLM endpoints where external arrivals do not pause when the SUT stalls (`W9-M01`, `W3-A03`). Note that an open schedule of *sessions* (`Gatling`, `Hyperfoil`, `Artillery`) can still execute closed, serially dependent requests inside each session.
- **Closed-Loop (fixed VUs + measured think time):** Valid **only** for strictly fixed-population systems (bounded terminal seats, fixed worker pools, batch ETL); never extrapolate closed-loop `p99` to open-arrival traffic.
- **Mandatory Generator Health Tuple (`V2 W3-Q5`, Fail-Closed):** First saturate a **trivial responder** to confirm generator headroom. Every load run MUST log `{mode, target_rps, achieved_rps, schedule_lag_p99_ms, dropped_iterations, client_cpu_pct, ephemeral_port_util_pct}` plus separate counters for intended, started, completed, errored, dropped, and in-flight work, and **invalidate the run** if `dropped_iterations > 0.1%`, `schedule_lag_p99 > 5%` of `p99`, `client_cpu_pct > 75%`, or `ephemeral_port_util_pct > 70%`. When scaling across $N$ independent drivers, partition the global target rate explicitly (running `-R` or identical JMeter/Fargate plans on $N$ hosts multiplies total demand $N\times$).

### Deep-Dive: `giltene/wrk2@44a94c17` Clock, Pipelining & Calibration Mechanics (`src/wrk.c`, `X3-01`)

Inspecting pinned `giltene/wrk2@44a94c17` (`src/wrk.c`) reveals four operational behaviors that silently distort latency reports when left undisclosed:
1. **Non-Monotonic Clock (`src/wrk.c#L675-L679`):** `time_us()` calls **`gettimeofday(&t, NULL)`** in **both** corrected and `-U` uncorrected modes—wall-clock NTP/chrony step adjustments directly corrupt recorded latencies.
2. **Batch-Start Anchors (`src/wrk.c#L518-L521, L624-L630`):** Under HTTP/1.1 pipelining, the primary `HdrHistogram` measures from **intended *batch* start** (`complete_at_last_batch_start`), while `-U` measures from **actual *batch* start**.
3. **Default Per-Response vs `-B` Final-Response Recording (`src/wrk.c#L554-L559, L719, L741-L743`):** By default `cfg->record_all_responses = true`, recording **every eligible pipelined response**; passing **`-B`** sets `record_all_responses = false`, recording **only the final response** (`!c->has_pending`) of the pipeline batch. Thus `2` completed pipelined responses yield `2` histogram samples by default vs `1` sample under `-B` (`"Samples ≠ Completions"`).
4. **Calibration & Stop-Boundary Decoupling (`src/wrk.c#L283-L287, L355-L356, L490, L503-L506`):** `calibrate()` calls `hdr_reset()` mid-run, and `now >= thread->stop_at` exits *after* incrementing `thread->complete++` and *before* `hdr_record_value()`—further separating histogram sample counts from total `complete` counts. Always publish `-B`/`-U` flags, calibration window, histogram sample count, and total completion count together.

```python
def wrk2_pipeline_discriminator(
    intended_batch_start_ms: int,
    actual_batch_start_ms: int,
    response_times_ms: list[int],
    record_all_responses: bool = True,
) -> dict:
    """Reproduces giltene/wrk2@44a94c17 src/wrk.c#L518-L559 batch recording."""
    intended, uncorrected = [], []
    total = len(response_times_ms)
    for idx, done_ms in enumerate(response_times_ms):
        has_pending = idx < total - 1
        if record_all_responses or not has_pending:
            intended.append(done_ms - intended_batch_start_ms)
            uncorrected.append(done_ms - actual_batch_start_ms)
    return {"intended_ms": intended, "uncorrected_ms": uncorrected, "completed": total}

# 2-response pipeline: intended start 0 ms, actual send 15 ms, responses at 30 ms and 35 ms
default_out = wrk2_pipeline_discriminator(0, 15, [30, 35], record_all_responses=True)
flag_b_out = wrk2_pipeline_discriminator(0, 15, [30, 35], record_all_responses=False)
assert default_out == {"intended_ms": [30, 35], "uncorrected_ms": [15, 20], "completed": 2}
assert flag_b_out == {"intended_ms": [35], "uncorrected_ms": [20], "completed": 2}
```

### Exhaustive 17-Tool Load Generator & Source-Line Clock Crosswalk (`W9 §8.2` × `W10-load-generator-modes.json`)

| Tool (Card & Verified Version) | Lang | Exact SPDX License & Cost Flag | Arrival & Rate Scope | Native `CO` Resistance & Exact Latency Clock Origin | H2 | H3 | gRPC | WS | Distributed Scaling & Self-Bottlenecking Risk |
| :--- | :---: | :--- | :--- | :--- | :---: | :---: | :---: | :---: | :--- |
| **`Nighthawk`** (`W9-T02`, rolling) | C++ | `Apache-2.0` (`0-EUR-OSS`) | **`--rps` is per-worker** (`N × --rps`); backpressured unless **`--open-loop`** | **Yes (`HdrHistogram`)**; `stream_decoder.cc#L74-L83`: starts on pool readiness after encode; inspect `queue_to_connect` & sequencer blocking separately | Yes | **Yes** | No | No | Distributor fans out across services (sum workers × `--rps`); watch ephemeral ports (`W9-F02`) & TLS CPU |
| **`Hyperfoil`** (`W9-T03`, `v0.30.0`) | Java | `Apache-2.0` (`0-EUR-OSS`) | Open `usersPerSec` phase-wide sliced across agents; closed `always` | **Yes (`HdrHistogram`)**; default clock starts at HTTP request prep (`PrepareHttpRequestStep.java`); **`compensateInternalLatency`** applies to the first HTTP request in a root open-model sequence | Yes | No | No | No | **OSS native** controller/agents; watch `maxSessions` & JVM GC if custom steps allocate |
| **`wrk2`** (`W9-T04`, `@44a94c17`) | C/LuaJIT | `Apache-2.0` (`0-EUR-OSS`) | Strict open `-R` per process (split across threads/conns) | **Yes (`HdrHistogram`)**; `gettimeofday()` in both modes; intended vs `-U` actual *batch* start; default every pipelined response vs `-B` last only (`src/wrk.c#L518-L559`) | No | No | No | No | Manual SSH fan-out (partition `-R` externally); HTTP/1.1 only; LuaJIT allocs |
| **`wg/wrk`** (`W9-T04` contrast) | C/LuaJIT | **`Modified Apache 2.0.1`** (`0-EUR-OSS`) | Fixed connections per process (closed-loop) | **No**; actual batch write to final response; shutdown `stats_correct` (`src/wrk.c#L162-L171`) adds inferred average-interval samples (not observed arrivals) | No | No | No | No | Manual; severe CO under saturation; HTTP/1.1 only; `> 2 yr` without pushes |
| **`oha`** (`W9-T05`, **`v1.17.0`** `2026-11-14`) | Rust | `MIT` (`0-EUR-OSS`) | Process-wide `-q` / burst scheduler or unpaced closed | **Partial-Open** (`--latency-correction` starts at pacer wake/enqueue in `src/client.rs#L1471-L1501`; captures worker queue delay, **misses late pacer wake**) | Yes | No | No | No | Single-node / manual shards; preserve pacer lateness separately; watch ephemeral ports |
| **`Fortio`** (`v1.77.0`) | Go | `Apache-2.0` (`0-EUR-OSS`) | Open (`-qps`) & closed per process | **Yes** (scheduled pacing; inspect target vs achieved rate) | Yes | No | **Yes** | No | Manual / K8s pods; Go scheduler/GC at `> 100k RPS` |
| **`h2load`** (`W9-T07`, `v1.71.0`) | C++ | `MIT` (`0-EUR-OSS`) | **`--rps` is per-client**; `-r` is process conn rate; timing script switches `-n` to **per-client** (`h2load.cc#L1137-L1170`) | Partial (`--log-file` starts at HTTP/2 `HEADERS` before-send callback; delayed intended departure is outside logged clock) | **Yes** | **Yes**\* | No | No | Single-node / manual; \*H3 requires `ngtcp2`+`nghttp3` build |
| **`k6`** (`W9-T01`, `v2.4.0`) | Go/JS | **`AGPL-3.0-only`** (`AGPL-COPYLEFT-CAUTION`) | Open `constant-arrival-rate` (iterations/scenario) & closed VU | **Yes** (if `dropped_iterations == 0`); `http_req_duration` = send+wait+recv (**excludes DNS/TLS/initial blocking**; dropped iterations emit no HTTP duration) | Yes | No | **Yes** | **Yes** | OSS `k6-operator` segments runs cleanly; watch `goja` JS RAM/CPU per VU & `maxVUs` cap |
| **`Gatling`** (`W9-T08`, `3.16.1`) | Scala/JVM | `Apache-2.0` core (`OPEN-CORE-PAID-FEATURES`) | `injectOpen` (users/s) & `injectClosed`; dependent scenario requests stay serial per user | **Yes** (open user starts); HTTP response time begins at send attempt (incl. DNS/TCP/TLS) to complete response/error (user-start delay precedes clock) | Yes | No | **Yes** | **Yes** | **Paid Enterprise** shards by default (`noShard` duplicates); Community requires manual sharding |
| **`Vegeta`** (`W9-T06`, `v12.13.0`) | Go | `MIT` (`0-EUR-OSS`) | Process-wide `-rate` with `-max-workers` cap (`0` = max speed) | **NO (`lib/attack.go#L548-L610`!)** — timestamp starts inside executing worker hit (excludes worker queue wait & nominal pacer deadline; `hdrplot` only plots!) | Yes | No | No | No | Manual Unix pipe fan-out; blocks at `-max-workers` ceiling |
| **`hey`** (minimal maint.) | Go | `Apache-2.0` (`0-EUR-OSS`) | Closed pool; **`-q` is per-worker** (ceiling `c × q`, `requester.go#L146-L193`) | **No**; per-worker sleep occurs before `makeRequest`; busy workers suppress starts | Yes | No | No | No | Single-node; closed worker stalling (`CO`); inactive |
| **`Goose`** | Rust | `Apache-2.0` (`0-EUR-OSS`) | Closed default | Configurable (`--co-mitigation`) | Yes | No | No | No | **Yes** (`gaggle` OSS); default mode is closed |
| **`ghz`** (`W9-T11`, **`v0.121.0`** `2025-12-07`) | Go | `Apache-2.0` (`0-EUR-OSS`) | Process-wide `--rps`; **`--async`** launches calls without waiting (`-c` no longer bounds in-flight!) | Partial (`stats_handler.go#L36-L52` uses gRPC `BeginTime`..`EndTime`, omitting pacer lag & metadata setup) | Yes | No | **Yes** | No | Single-node / manual; watch unbounded in-flight under `--async` & Protobuf GC |
| **`Locust`** (`W9-T09`, `v2.48.0`) | Python | `MIT` (`0-EUR-OSS`) | **Closed default** (`constant_throughput` caps tasks/s per user) | **No**; `HttpSession.request` wraps `requests` with `perf_counter`; **`stream=True` can return before body read** | No\* | No | Plugin | Plugin | **OSS ZeroMQ** master/workers; Python GIL/`gevent` saturates early |
| **`Apache JMeter`** (`W9-T10`, `v5.6.3`) | Java | `Apache-2.0` (`0-EUR-OSS`) | Closed `Thread Group` default; `Open Model Thread Group` open arrivals | **No** (unless Open Model TG); `Elapsed` = send..last byte, `Latency` = send..initial response (nominal arrival outside both) | Plugin | No | Plugin | Plugin | **RMI replicates full plan on every remote engine** (must partition manually); heavy thread RAM/GC |
| **`Artillery`** (`W9-T12`, `v2.0.34`) | Node.js | `MPL-2.0` / **Azure `BSL`** (`OPEN-CORE-PAID-FEATURES`) | Open `arrivalRate` (VUs/s per runner; `maxVusers` cap) | Partial; **`http.response_time` is TTFB — MUST use `http.total` for full response**; watch Node `ELU` & skipped VUs | Yes | No | No | **Yes** | **AWS Fargate `--count` multiplies script load** by worker count; hosted runs bill |
| **`NBomber`** (`W9-T13`, `v6.7.1` `2026-10-16`, `NBomber.Http v7.0.0`) | .NET/C# | **`NBomber License Agreement 3.2`** (`NON-OSI-COMMERCIAL`: free personal/academic only; paid for orgs; not OSI-permissive) | Open `Inject(rate, interval)` (scenario instances/interval) & closed `KeepConstant` | Partial (`Step.Run` `Step.fs#L11-L22` times awaited callback only — nominal injection time is outside step metric) | Yes | Yes | Plugin | Plugin | NATS Coordinator/Agents (Local Dev Cluster caps at 1 Coord + 2 Agents + 1 min stop; paid Enterprise Cluster) |

*\*`Locust` `FastHttpUser` is HTTP/1.1 by default (HTTP/2 requires custom `httpx`/`h2`). Note: `wrk2` (`Apache-2.0`, CO-corrected) is strictly distinct from `wg/wrk` (`Modified Apache 2.0.1`, closed-loop).*

### Ephemeral Port Exhaustion (`TIME_WAIT`) & `nf_conntrack_max` (`W9-M02`, `W9-F02`, `V2 W9-Q2`)

For $M$ client source IPs hitting one `(dst_ip, dst_port)` with ephemeral port range $[p_{\text{lo}}, p_{\text{hi}}]$, Linux hardcoded `TCP_TIMEWAIT_LEN = 60 s` (note: `tcp_fin_timeout` does **not** change `TIME_WAIT`!), and mean requests per connection $K$:

$$P_{\text{avail}} = p_{\text{hi}} - p_{\text{lo}} + 1, \qquad \lambda_{\text{conn,max}} = \frac{M \cdot P_{\text{avail}}}{T_{\text{TW}}}, \qquad \lambda_{\text{req,max}} = K \cdot \lambda_{\text{conn,max}}$$

- **Default Linux (`[32768, 60999]` -> `28,232` ports, `M = 1`, `K = 1`):** Hard `EADDRNOTAVAIL` wall at **`470.53 conn/s`**.
- **Tuned range (`[1024, 65535]` -> `64,512` ports):** Still caps at **`1,075.20 conn/s`** (`4,300.80 conn/s` with `M = 4` IPs).
- **Default Linux with HTTP keep-alive (`K = 100`):** Jumps **`100×`** to **`47,053.33 req/s`**.
- **Kubernetes `nf_conntrack_max` Cliff (`V2 W9-Q2`):** Under `kube-proxy` `iptables`/`IPVS`, every new 5-tuple holds a kernel `conntrack` entry for `120 s` `TIME_WAIT` by default, silently dropping `SYN` packets before ephemeral ports exhaust. Enable HTTP keep-alive/HTTP2 pooling, size `nf_conntrack_max`, or deploy **`Cilium` eBPF kube-proxy replacement** (`W2-T15`) with sized BPF CT maps.

---

## 4. Service Mesh Data-Plane Tax (`W9-M12`, `W9-P08`, `W9-A10`)

Traditional per-pod Envoy sidecar meshes intercept every RPC twice (client pod -> `iptables` -> client Envoy -> wire -> server Envoy -> `iptables` -> server pod). `Zhu et al.` (*MeshInsight*, SoCC 2023, `10.1145/3620678.3624652`, `W9-P08`) measured **up to `+269%` latency inflation** and **up to `+163%` vCPU core overhead**, proving bottlenecks split cleanly by mode: **L7 protocol parsing/serialization** dominates HTTP/gRPC proxying, whereas **localhost IPC and socket copies** dominate TCP proxying.

- **Sidecar-less Alternatives:** **`Cilium` eBPF** (`W2-T15`, socket-level map bypass) and **`Istio Ambient`** (node-shared `ztunnel` for L4 mTLS + optional disaggregated L7 `waypoint` proxies) eliminate $O(N_{\text{pods}})$ sidecar RAM and skip L7 parsing on L4-only paths.
- **Mandatory 3-Cell Ablation (`W9-A10`):** Measure identical K8s nodes across (1) direct pod-to-pod (`no-mesh`, over `Cilium` baseline), (2) L4 mTLS only (`ztunnel`/WireGuard), and (3) L7 policy (`sidecar` vs `Ambient waypoint`), summing `vCPU_app + vCPU_proxy + vCPU_daemonset` so proxy cost is never hidden in a system namespace.

---

## 5. Consensus & Raft Quorum Tail Latency (`W9-M13`, `W9-P05`, `W9-F03`, `V3-CD04`)

A critical architectural distinction (`V3-CD04`) separates **symmetric / leaderless quorums** (Dynamo, Cassandra, EPaxos — any $Q$ of $N$ replicas suffice) from **leader-mandatory Raft** (`etcd`, `CockroachDB`, `TiKV`, `Redpanda`, `Kafka KRaft`, `NATS JetStream` — the leader's own durable write is mandatory on every commit alongside $Q - 1$ of $N - 1$ followers).

### Exact Order Statistics & General Multi-AZ Physical Form

Under identical independent per-node commit CDF $F(t)$:
- **Symmetric $Q$-of-$N$ Quorum:** $F_{Q:N}(t) = \sum_{k=Q}^{N} \binom{N}{k} [F(t)]^k [1 - F(t)]^{N-k}$.
- **Leader-Mandatory Raft (simplified identical-$F$ case):** $F_{\text{Raft}}(t) = F(t) \cdot F_{(Q-1):(N-1)}(t)$.
- **General Multi-AZ / Leader-Pause Form (`V3-CD04`):** In real multi-AZ clusters, followers suffer distinct network RTTs ($\text{RTT}_i$) and a leader GC/CPU pause ($X_{L,\text{pause}}$) delays *both* local WAL persistence and `AppendEntries` dispatch:

$$T_{\text{Raft}} = X_{L,\text{pause}} + \max\!\left(X_{L,\text{wal}},\; \bigl(\text{RTT}_i + X_{i,\text{wal}}\bigr)_{(Q-1):(N-1)}\right)$$

### Exact Worked Comparison (`W9-F03` + `V3-CD04` Reconciliation)

Using `W9-F03`'s bimodal single-node mixture ($p_s = 0.05$, $\mu_{\text{fast}} = 2.0\text{ ms}$, $\mu_{\text{slow}} = 50.0\text{ ms}$, single-node `p99 = 80.47 ms`):

| Topology & Quorum Model | Healthy `p99` | Degraded (`1` Node Down) `p99` | Engineering Takeaway |
| :--- | :---: | :---: | :--- |
| **Single Node** ($1$-of-$1$) | `80.47 ms` | Unavailable | Baseline single-node `fsync`/GC tail. |
| **Symmetric / Leaderless `N = 3`** (`2`-of-`3` -> `2`-of-`2`) | **`8.12 ms`** | **`115.00 ms`** (`14.17×` cliff; `p=0.05` exceed `0.725% -> 9.750%`) | Healthy `2`-of-`3` masks 1 straggler, but losing 1 node eliminates all tail margin. |
| **Symmetric / Leaderless `N = 5`** (`3`-of-`5` -> `3`-of-`4`) | **`5.50 ms`** | **`11.84 ms`** (`p=0.05` exceed `0.116% -> 1.402%`) | Retains 1-straggler tolerance even during a 1-node outage or rolling upgrade. |
| **Leader-Mandatory Raft `N = 3`** (Leader + `1`-of-`2` -> Leader + `1`-of-`1`) | **`80.96 ms`** | **`115.00 ms`** | **Quorum NEVER hides leader WAL/GC stalls** — `80.96 ms`, NOT `8.12 ms`! |
| **Leader-Mandatory Raft `N = 5`** (Leader + `2`-of-`4` -> Leader + `2`-of-`3`) | **`80.49 ms`** | **`83.24 ms`** ($F(t)\cdot F_{2:3}(t)$) | Still bounded below by leader `p99` (`80.47 ms`); avoids the `115 ms` cliff during follower outage. |
| **All-`3` Synchronous** (`3`-of-`3`) | `135.24 ms` | Unavailable | Tail amplification across every replica. |

---

## 6. Chaos Engineering, Fault Injection & Deterministic Simulation Testing (`DST`)

- **`Toxiproxy v2.13.0` (`W9-T22`, `MIT`) vs Kernel `tc netem` (`W2-A10`):** Use `Toxiproxy` for unprivileged deterministic L4/L7 TCP fault injection (`latency`, `jitter`, `bandwidth`, `slow_close`, `timeout`, `reset_peer`, `slicer`) in Stage 2/3 CI (remembering it adds a userspace proxy hop — measure baseline with proxy active). Use **`tc netem`** for kernel-level packet loss, ECN, BBR, and QUIC tests — **always paired with an `IFB` (Intermediate Functional Block) device for ingress shaping** because `tc netem` shapes egress only (`V2 W9-Q2`).
- **`Chaos Mesh v2.8.8` (`W9-T23`, `Apache-2.0`) & `LitmusChaos` (`Apache-2.0`):** Kubernetes-native pod kills, network partitions, FUSE I/O delays, DNS failures, and clock skew paired with open-loop load generators to quantify failover recovery and metastable retry-storm resistance (`Huang OSDI 2022`: `21` failures analyzed in body/Table 1, abstract cites `22`).
- **`Jepsen v0.3.16` (`EPL-1.0` for `jepsen`/`txn`; `EPL-2.0 OR (GPL-2.0-or-later WITH Classpath-exception-2.0)` strictly in `antithesis/project.clj`) & `Maelstrom v0.2.4` (`EPL-1.0`, `W9-T24`):** Linearizability/serializability (`Elle`/`Knossos`) plus throughput/latency audits under real asymmetric partitions and `SIGKILL` — preventing "fast but corrupt" storage/consensus winners.
- **Deterministic Simulation Testing (`tokio-rs/turmoil v0.7.2`, `W9-T25`, `MIT`; FoundationDB Flow `W9-P13`; TigerBeetle `VOPR`):** **Strict Separation Rule (`W9-A11`):** DST replaces wall-clock time, sockets, and disks with single-threaded virtual clocks and seeded PRNGs. Run DST in pre-merge CI **strictly for protocol safety, liveness, partition, and retry correctness** — **NEVER treat simulated DST timestamps or ops/s as real-hardware latency or throughput proxies** (validate physical performance separately on real clusters).

---

## 7. Backend, Load & Resilience Tool Support Matrix

| Tool (Canonical ID) | Verified Release & Date | Exact SPDX / Cost Flag | Linux Bare-Metal | Linux Cloud / KVM VM | Containers / K8s | macOS (Apple Silicon) | Windows | Mobile (iOS / Android) | Browser |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`Nighthawk`** (`W9-T02`) | Rolling `main` | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `PARTIAL(via Docker/Linux container)` | `PARTIAL(via WSL2/Docker)` | `HOST-ONLY` | `HOST-ONLY` |
| **`Hyperfoil`** (`W9-T03`) | `v0.30.0` (`2026-10`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(JVM CLI; native epoll Linux-only)` | `HOST-ONLY` | `HOST-ONLY` |
| **`k6`** (`W9-T01`) | `v2.4.0` (`2026-11-12`) | `AGPL-3.0-only` (`AGPL-COPYLEFT-CAUTION`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `HOST-ONLY` | `PARTIAL(k6 browser/CDP module)` |
| **`wrk2`** (`W9-T04`) | Rolling `master` (`@44a94c17`, `Slow-Maintenance`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `PARTIAL(LuaJIT ARM64 manual build)` | `PARTIAL(WSL2 only)` | `HOST-ONLY` | `HOST-ONLY` |
| **`oha`** (`W9-T05`) | **`v1.17.0` (`2026-11-14`)** | `MIT` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `HOST-ONLY` | `HOST-ONLY` |
| **`Vegeta`** (`W9-T06`) | `v12.13.0` (`2025-10-31`) | `MIT` (`0-EUR-OSS`; **NO native CO**) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `HOST-ONLY` | `HOST-ONLY` |
| **`h2load`** (`W9-T07`) | `v1.71.0` (`2026-11`) | `MIT` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `PARTIAL(HTTP/3 requires custom ngtcp2/nghttp3)` | `PARTIAL(WSL2/MSYS2)` | `HOST-ONLY` | `HOST-ONLY` |
| **`ghz`** (`W9-T11`) | **`v0.121.0` (`2025-12-07`)** | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `HOST-ONLY` | `HOST-ONLY` |
| **`Toxiproxy`** (`W9-T22`) | `v2.13.0` (`2026-10-14`) | `MIT` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `HOST-ONLY` | `HOST-ONLY` |
| **`Chaos Mesh`** (`W9-T23`) | `v2.8.8` (`2026-11-06`) | `Apache-2.0` (`0-EUR-OSS`) | `PARTIAL(Chaosd standalone only)` | `PARTIAL(Chaosd or K8s node)` | `FULL` | `UNSUPPORTED(Linux kernel & K8s required)` | `UNSUPPORTED(Linux kernel required)` | `UNSUPPORTED(K8s server platform)` | `UNSUPPORTED(K8s server platform)` |
| **`Jepsen` / `Maelstrom`** (`W9-T24`) | `v0.3.16` / `v0.2.4` | **`EPL-1.0`** (`jepsen`/`txn`; `antithesis/` only `EPL-2.0 OR GPL-2.0-or-later WITH Classpath-exception-2.0`) / `EPL-1.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `PARTIAL(Maelstrom FULL; Jepsen via Docker/VM)` | `PARTIAL(Maelstrom JVM; Jepsen Linux/Docker)` | `UNSUPPORTED(distributed server harness)` | `UNSUPPORTED(distributed server harness)` |
| **`tokio-rs/turmoil`** (`W9-T25`) | `v0.7.2` (`2026-04-24`) | `MIT` (`0-EUR-OSS`; DST correctness only) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `UNSUPPORTED(Rust Tokio harness)` | `UNSUPPORTED(Rust Tokio harness)` |

### Quarantined Archived Benchmark Suites (Historical Snapshots Only)

| Repository | Status | Replacement |
| :--- | :--- | :--- |
| **`TechEmpower/FrameworkBenchmarks`** | **`Sunset & Archived (2026-03-24)`** (`issues/10932`) | Historical reference only; run realistic TLS/DB/bounded-queue app benchmarks with `Nighthawk` (`--open-loop`) or `Hyperfoil`. |

---

## Cross-Links

- [← Wiki Index](../index.md) · [Measurable Dimensions Matrix](../01-measurable-dimensions-matrix.md) · [OSS Tools Catalog](../09-oss-tools-catalog.md)
- **OS, Network & Language Layers:** [Memory, OS, I/O, Network & Energy](../04-memory-caches-os-io-network-energy.md) · [Systems Languages](../06-languages/systems.md) · [Managed, JIT & GC](../06-languages/managed-jit-gc.md) · [Dynamic & Scripting](../06-languages/dynamic-scripting.md)
- **Sibling Frameworks:** [Databases, Storage & Data](./databases-storage-data.md) · [Frontend Web](./frontend-web.md)
- **Methodology & Blueprints:** [Scientific Methodology & Statistics](../05-scientific-methodology-and-statistics.md) · [Rust Async API (`BP-02`)](../08-e2e-app-blueprints/rust-apps.md) · [Databases & Distributed Blueprint (`BP-08`)](../08-e2e-app-blueprints/databases-distributed.md) · [Playbooks, Disambiguations & Crimes](../11-playbooks-disambiguations-and-crimes.md)
