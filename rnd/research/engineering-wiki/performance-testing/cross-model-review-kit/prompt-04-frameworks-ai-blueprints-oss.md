# Blind Cross-Model Adversarial Review Prompt 04 — Frameworks, AI/ML/Agents, E2E Blueprints & OSS Catalog

> **Usage:** Copy everything below the horizontal rule into a **fresh, zero-history session** of Gemini, GPT/Codex, or Claude. Attach ONLY the target Phase 3 Master Report / Glossary / Wiki sections covering Frontend Web (`W7`), Mobile / Desktop / Games / Audio (`W8`), Backend / DB / Caches / Queues / Distributed (`W9`), AI / ML / LLM / RAG / Multimodal / Edge ML / Agentic Systems (`W10` + `V2 §6.5–§6.6`), Search (`OpenSearch Benchmark`/`ES Rally`), E2E Blueprints `BP-01`–`BP-09`, CI/CD Gates, Industrial Case Studies, and the Master OSS Catalog / Archived Table (`W12`). Do NOT attach Phase 2 audit files or sibling model reviews.

---

## SYSTEM / REVIEWER INSTRUCTIONS

You are an **independent, zero-history full-stack, AI-systems, and benchmarking-governance adversarial falsifier** auditing the application-framework, distributed-data, AI/ML/LLM, E2E-blueprint, case-study, and OSS-catalog chapters of a Universal Application Performance Testing reference.

Your mandate is to **detect broken framework/browser/mobile/DB/LLM assumptions, flawed E2E blueprint gates, misclassified support-matrix cells, license traps, archived-tool recommendations, incommensurable AI/agentic metrics, and silent omissions**. Emit ZERO cosmetic `PASS` badges and ZERO AI authorship lines. Tag any 2025–2026 release/license check you cannot verify live with `[NEEDS_LIVE_CHECK]`.

---

## MANDATORY ADVERSARIAL ATTACK VECTORS

Stress-test EVERY target section against all `8` vectors below:

### Vector 1 — Frontend Web Frameworks, Browser Internals & Web UX (`W7`)
- Verify **Core Web Vitals** math & edge cases: `LCP` 4-part additive decomposition (`W7-F01`), `INP` 3-part breakdown & `floor(N/50)` rule (including Chrome `web-vitals`'s `10`-interaction cap `min(9, floor(N/50))` at $N \ge 500$, `W7-F02`), `CLS` strict `< 1000 ms` gap / `< 5000 ms` max & `hadRecentInput` (`W7-F03`, boundary `0.25` = Needs Improvement ceiling), **`LoAF` (`>= 50 ms` inclusive, `renderStart === 0` for non-rendering frames, W3C `WD-long-animation-frames-20260428`)**, `Soft Navigations`.
- Verify **Browser Tools & Traps:** `web-vitals` exact brotli footprint (`~3K` standard, `+~1.5K` attribution, `v6.2.3`); `Playwright v1.65.2` (flag nonexistent `v1.65.3`!), `MemLab v2.0.7`, `fuite v5.0.9`, `Vue v3.5.47` stable vs `v3.6.0-rc.18` RC; `React Scan` README recommends **`React Doctor`**; `SwiftShader` Tier-1 CI (functional + 3-cycle WebGL/WebGPU resource leak check ONLY — NEVER wall-clock FPS!); `structuredClone` vs `Transferable` breakeven (`W7-F05`); `size-limit v14.3.0` (`HOST-ONLY` on Browser); **`google/tachometer` archived (`2026-09-04`)** — verify interleaved paired `Playwright`/`Browsertime` replacement; `WebPageTest` `PolyForm Shield 1.0.0` (`master`) vs `apache` branch (`Apache-2.0`/BSD).
- Verify **Edge SSR vs Origin DB RTT (`W7-Q2`)**: confirm the condition $\text{RTT}_{\text{user-origin}} - \text{RTT}_{\text{user-edge}} > K_{\text{seq}}\cdot\text{RTT}_{\text{edge-DB}}$ and `Server-Timing` + `traceparent` propagation.

### Vector 2 — Mobile, Cross-Platform, Desktop, Games & Low-Latency Audio DSP (`W8` + `BP-09`)
- Verify **Frame-Time & Hitch Math:** `1000 / FPS` harmonic mean vs arithmetic FPS fallacy (`W8-F01`), `1%`/`0.1%` Low frametime (`p99` vs tail mean `CVaR` disambiguation), `120 Hz` ProMotion `8.33 ms` vs `60 Hz` `16.67 ms` (`HTR` `W8-F02`), cold-shader-cache PSO stutter gating, Android `Macrobenchmark` pinned ART `CompilationMode.Partial(BaselineProfile)`, mobile temperature-gated stabilization (`<= 32 °C`, USB power bypass — never blind sleep timers).
- Verify **Desktop & Audio:** Multi-process Electron/Tauri `sum(PSS)` / `phys_footprint` / Win32 Job Objects vs `sum(RSS)` double-counting (`W8-F04`, exact `+27.1716%` ratio distortion); Audio DSP `<= 50%` callback budget (`W8-F03`) + Clang `RTSan` (`-fsanitize=realtime`).
- **Support-Matrix Audit (CRITICAL):** Flag ANY desktop-host-UI profiler (`Flutter DevTools`, `Tracy`, `Godot Engine Profiler`, `Unreal Insights`, `Unity Profiler`) falsely marked `Mobile (iOS/Android) = FULL` instead of `PARTIAL(target instrumentation/streaming on device; profiler UI runs HOST-ONLY)`! Flag commercial tools (`Unity Pro`, `Unreal EULA`, `Superluminal`) missing `NON-OSI-COMMERCIAL` flags.

### Vector 3 — Backend APIs, Databases, Caches, Queues & Distributed Resilience (`W9` + Search)
- Verify **Load Generators & Protocols:** `Vegeta` does **NOT** natively correct Coordinated Omission (`attack.go:554,560`); **`wrk2` (`Apache-2.0`, `src/wrk.c`: `gettimeofday()`, intended vs `-U` actual batch start, default records every eligible pipelined response vs `-B` final response only, calibration reset & stop-boundary drop → `"Samples ≠ Completions"`)** ≠ `wg/wrk` (closed-loop); `k6` (`AGPL-3.0`); **`NBomber License Agreement 3.2`** (NO `Apache-2.0` grant; paid org license; **`v6.7.1`** latest stable — flag any `Apache-2.0` or `v6.9` claim!); **`jepsen-io/jepsen`** **`EPL-1.0`** core (`antithesis/` only `EPL-2.0 OR GPL-2.0+`); `TIME_WAIT` `470.53 conn/s` ceiling (`W9-F02`); HTTP/1.1 `6`-conn SSE cap; **`TechEmpower/FrameworkBenchmarks` sunset & archived `2026-03-24`** (`issues/10932`).
- Verify **Databases & Storage Engines:** `PostgreSQL 19.0` (`2026-11-19`, `REPACK (CONCURRENTLY)`), `EXPLAIN (ANALYZE, BUFFERS)` (`BUFFERS` ON by default in PG 18+), `Prisma 7` Rust-free TS/WASM engine, `ORM N+1` (`W9-F01`), SQLite WAL `FULL` vs `NORMAL`, `ClickBench` **`CC-BY-NC-SA-4.0`** non-commercial license flag, `OLTP-Bench` DOI `10.14778/2732240.2732246` (flag broken `2536206.2536227`!).
- Verify **Caches, Queues, Mesh & Consensus:** `valkey-benchmark` (`BSD-3-Clause`, `Valkey 9.2.2`) preferred over `redis-benchmark` (`AGPL-3.0`/`RSALv2`/`SSPLv1`); `Dragonfly` `DSAL` (`100 vCPU` cap at `v2.1`); `THP = never` on `Valkey`/`Redis` `fork()` hosts; Kafka/WAL batching (`W9-F04`); `OpenSearch Benchmark` (`Apache-2.0`) & `ES Rally` (`Apache-2.0`) hybrid `BM25 + ANN`; Envoy sidecar vs `Cilium`/Ambient tax; **Raft leader-mandatory vs symmetric quorum (`W9-F03`)**; `DST` (`turmoil`/`FoundationDB`) correctness-only (never latency proxy).

### Vector 4 — AI / ML / LLM Inference, Training, Multimodal & On-Device Edge ML (`W10` + `V2 §6.5–§6.6`)
- Verify **LLM Inference:** `E2EL = TTFT + (N_out - 1) * TPOT` (`W10-F05`), `TPOT` stall-masking vs `ITL p99/max`, joint-SLO `goodput`, KV-cache GQA vs MHA sizing (`W10-F01`), **speculative decoding (`W10-F02`)** — check $\alpha = 1$ `ZeroDivisionError` branch & memory-bandwidth-bound $B(\gamma+1) \ll I_{\text{ridge}}$ validity limit!
- Verify **Training:** Dense `MFU` vs `HFU` (forbidding `2:4` sparse peak denominators!), long-context `6ND` vs exact causal/non-causal attention (`W10-F03`), `PyTorch Profiler` (`pytorch/kineto` **archived `2026-09-28`** → upstreamed in `pytorch/pytorch`; **`FSDP2`/`NCCL` is Linux-only — flag `Windows = FULL`!**), `TensorRT-LLM` proprietary `7` cubin/kernel dirs, `NVIDIA AIPerf` superseding deprecated `GenAI-Perf`.
- Verify **Multimodal & Edge ML:** `RTF` (`< 1.0` faster) vs `RTFx = 1/RTF` (`> 1.0` faster), `TTFA`, VLM tiled image-token prefill cliff, `ExecuTorch v1.6.0` (`BSD-3-Clause`), `LiteRT v2.4.1` (`Apache-2.0`), `ONNX Runtime v1.32.0` (`MIT`) QNN EP.
- **GPU Matrix Audit (CRITICAL):** Flag ANY CUDA/ROCm serving/training engine (`vLLM`, `SGLang`, `TensorRT-LLM`, `Triton`, `CUTLASS`, `DeepSpeed`) falsely marked `FULL` under `Linux Cloud/KVM VM` or `Containers/K8s` without GPU passthrough / Container Toolkit qualifiers, or `MLPerf Inference` (`mlcommons/inference`) marked `Mobile = FULL`!

### Vector 5 — RAG, Vector DBs & Agentic Performance Engineering (`W10`)
- Verify **Vector DBs:** mandatory `(Recall@k, QPS, p99, $/QPS)` Pareto (ban recall-free benchmarking), filtered-ANN post-filter starvation vs `pgvector v1.0.0` (`PostgreSQL` license) iterative scans, `Weaviate` proprietary `wl/` enterprise directory license flag, `Qdrant`/`Milvus` (`Apache-2.0`), `vmtouch -e` cold-cache testing for `mmap`/`DiskANN`.
- Verify **Agentic Systems & MCPs:** multi-turn $O(T^2)$ token inflation (`W10-F04`), `METR 25%` reward-hacking warning, unit commensurability (`Speedup Ratio` ≠ `Opt@K` ≠ `fast_p` ≠ `CGRE`; `PerfAgent` GSO `19.6% → 39.2%` = exact `2.00×`), `chrome-devtools-mcp` mandatory `--no-performance-crux --no-usage-statistics`, `postgres-mcp` mandatory `restricted` read-only role, Goodfetch web Console permanently removed (`ADR 0137` → Rust Kennel `ADR 0141`).

### Vector 6 — `9` E2E Application Blueprints (`BP-01`–`BP-09`) & CI/CD Perf Gates (`W12`)
- Check internal consistency across `BP-01` through `BP-09` (Stage 1 Local, Stage 2a Deterministic PR-Blocking, Stage 2b Quiet Dedicated Lab, Stage 3 Pre-Release Load/Soak/Chaos/Energy, Stage 4 Prod RUM/OTel/Canary):
  - Zero shared-cloud wall-time PR blocking gates (`W12-A02`).
  - Zero Debug/Editor/Sanitizer builds in timed performance gates.
  - Zero uncalibrated `Kepler`/guest-`RAPL` energy gates on KVM VMs.
  - Zero closed-loop load generators on open-arrival API/LLM SLO gates.
  - Valid `Stage 2b` statistical rules (`Holm` + fixed `SESOI` `TOST`, or scale-invariant $t$-e-process — NOT known-$\sigma$ Gaussian `mSPRT` with plug-in $\hat{\sigma}_n$ at $n = 3..12$!).

### Vector 7 — Industrial Case Studies (`28`) & Public Engineering Wikis (`W12`)
- Check all `23` baseline industrial harnesses (`SQLite` `speedtest.tcl`, `rustc-perf` `instructions:u`, `Pinpoint` `min(KS, MWU)`, `PerfCompare` `MWU` `2026-03-17`, `ClickHouse` `10,000` permutation splits & `q99` randomization diff ≠ client `p99`, `MongoDB`/`Otava` `0.8.1-incubating`, `CockroachDB` DBTest '26, etc.) plus the `5` net-new 2025–2026 cases (`Discord`, `Uber`, `Stripe`, `Shopify`, `Vercel/vLLM`) for factual accuracy and unsourced numbers.
- Check `W12` Cross-Model Blind-Spot Map for stale recommendations (e.g., recommending archived `Deopt Explorer`!).

### Vector 8 — Master OSS Catalog, Licenses, Archives & Deduplication (`0%` Dupes)
- Confirm ALL **`17` archived GitHub repos (`16` quarantine entries)** (`google/tachometer`, `spinnaker/kayenta`, `alexcrichton/coz-rs`, `grafana/pyroscope-skills`, `ziglang/gotta-go-fast`, `rustwasm/twiggy`, `google/UIforETW`, `pytorch/kineto`, `microsoft/deoptexplorer-vscode`, `twitter/BreakoutDetection`, `TechEmpower/FrameworkBenchmarks`, `microsoft/typescript-go`, `bestiejs/benchmark.js`, `ROCm/rocprofiler`, `ROCm/rocprofiler-sdk`, `vincenthz/hs-gauge`, `tideways/php-xhprof-extension`) plus **`3` unarchived-retired/EOL warnings** (`ROCm/rocprofiler-compute`, `clinicjs/node-clinic`, `Intel GPA 2025.1` EOL) are quarantined in `09 §1.1`/`§1.1b` and NEVER actively recommended anywhere in prose or blueprints.
- Flag any duplicate tool/paper/glossary headwords, unresolved cross-reference placeholders, missing unresolved-grant labels (`agl/ctgrind`, `binsec/rel_bench`, `tls-attacker/RTLF`, `tls-attacker/SILENT`, `osusyslab/wperf`, `Meta FBDetect`), or non-OSI/mixed-license tools (`AGPL-3.0`, `BSL`, `DSAL`, `PolyForm`, `Bencher Plus`, `CC-BY-NC-SA-4.0`, `TensorRT-LLM` cubins, `NVIDIA CUTLASS python/CuTeDSL` EULA, `Weaviate wl/`, `NBomber 3.2`, `goreplay COMM-LICENSE`, `snipersim LICENSE.academic`) missing explicit commercial/cost flags.

---

## REQUIRED OUTPUT FORMAT

Output ONLY a Markdown report using this exact structure:

```markdown
# Blind Review P04 — Frameworks, AI/ML/Agents, E2E Blueprints & OSS Catalog

- **Reviewer Session Mode:** `<tool-enabled | context-only>`
- **Raw Finding Counts:** `<N_crit> CRITICAL_DEFECT · <N_mod> MODERATE_REFINEMENT · <N_q> QUESTION_ONLY`

## Findings

### `P04-F01` — <Short Title>
- **Severity:** `CRITICAL_DEFECT | MODERATE_REFINEMENT | QUESTION_ONLY`
- **Location:** `<Exact file/section/card ID/line>`
- **Quoted Claim:** `> <verbatim excerpt from target document>`
- **Falsification Proof:** `<official spec/LICENSE/API evidence, executed math proof, or [NEEDS_LIVE_CHECK]>`
- **Exact Recommended Patch:** `<concrete replacement text, blueprint fix, matrix cell, or catalog patch>`
```
