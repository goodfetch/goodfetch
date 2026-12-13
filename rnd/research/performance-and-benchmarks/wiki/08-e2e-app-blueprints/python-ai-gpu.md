[← Wiki Index](../index.md) | [Previous: BP-05, BP-06 & BP-09: Desktop, Mobile & Games](./desktop-mobile.md) | [Next: BP-08: Databases & Distributed](./databases-distributed.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

# E2E Blueprint: Python, AI, LLM Serving, Training, RAG, Multimodal & Agents (`BP-07`)

> **Quick Navigation & Key Takeaways**
> - **Proposed-Experiment Disclaimer:** This blueprint is a **proposed experimental design and budget template** grounded in primary-verified GPU, serving, and statistical laws—latency SLOs, batch ceilings, quality margins, and energy/cost budgets MUST be measured live on the actual model, corpus, and accelerator partition.
> - **Streaming & Oracle Contracts (`X3-23`, `X3 §6.2`):** `TTFT` ends strictly at the first **token-bearing** event (excluding headers, empty SSE, or role-only deltas); multi-token SSE chunks MUST be labeled **inter-chunk latency** rather than `ITL`; **`TPOT` is undefined for `N_out = 1`**; validate client saturation against a **trivial streamer**; never apply exact text-equality oracles to open-ended stochastic outputs (while always failing empty streams, unsupported citations, or truncated answers).
> - **Arbitrated 2026 Silicon, KV-Cache & License Catches (`X1-D05`, `X1-D06`, `X1-D10`, `X3-12`):** Add **`B200 SXM`** (`2,250 TFLOP/s` dense BF16, `8.0 TB/s` peak datasheet HBM3e, `281.25 FLOP/B`) alongside H100 (`295.22 FLOP/B`) and H200 (`206.04 FLOP/B`), labeling datasheet HBM peaks separately from measured sustained BW; combine `W10-F01` Llama-3.1-70B sizing with `W2-F05` PagedAttention block slack; flag **`NVIDIA CUTLASS v4.9.0`** `python/CuTeDSL` proprietary NVIDIA EULA (`MIXED-LICENSE`); note **`pytorch/kineto` archived `2026-09-28`** into `pytorch/pytorch v2.15.0`, **`ROCm/rocm-systems` `therock-10.2`**, and **`Scalene 2.0+`** full Windows memory profiling.
> - **Async & Remote-API Walls:** Synchronize asynchronous device queues explicitly (`torch.cuda.Event` + `torch.cuda.synchronize()`; **`jax.block_until_ready()`**); remote hosted APIs hide GPU, batching, KV blocks, and energy (record missing fields distinctly from `0`).
> - **Sections:** [Target SLOs & Formulas](#target-archetype-slos-key-metrics--budget-formulas) · [Stage 1 Local Dev](#stage-1--local-developer-profiling--microbenchmarking) · [Stage 2a CPU PR Gates](#stage-2a--pr-blocking-deterministic-gates-shared-cpu-only-ci-runners) · [Stage 2b GPU Serving Gate](#stage-2b--quiet-dedicated-gpu-serving-gate-decoupled-cadence-w12-q5) · [Stage 3 Coupled Quality NI & Release](#stage-3--modelquantprompt-coupled-quality-ni--pareto-soak--unit-economics) · [Stage 4 Production](#stage-4--production-observability-gpu-fleet-telemetry--otel-genai) · [Anti-Patterns](#anti-patterns--traps-specific-to-bp-07)

This page defines **`BP-07`**, the end-to-end 4-stage (with Stage 2a/2b split and decoupled GPU CI cadence) performance engineering lifecycle for **Python / AI / LLM Inference, Distributed GPU Training, RAG & Filtered-ANN Vector Pipelines, Multimodal/Speech Models, and Multi-Turn Agentic Services**.

**Canonical Crosswalk:** `BP-07` (`W12 §8.1` Blueprint 7 + `V2 §6.5` Multimodal · Primary annexes: `W1`, `W2`, `W3`, `W6`, `W9`, `W10`, `W11`, `W12`).

```mermaid
flowchart LR
    S1["Stage 1: Local Dev\nTop-down GPU triage (nsys/HTA -> Python -> NCCL -> ncu)"]
    S2A["Stage 2a: PR Blocking (CPU-Only)\nWire cassettes, prefix lock, pytest-memray, CountedWork"]
    S2B["Stage 2b: Serving Engine PRs (GPU)\nOpen-loop SLO Goodput + trivial streamer + greedy T=0 parity"]
    S3["Stage 3: Model/Quant/Prompt PRs & Release\nCoupled Quality NI (N>=59) + Pareto, $/1M tok, J/1k tok, SCI"]
    S4["Stage 4: Production\nDCGM/NVML, TTFT/ITL histograms, OTel GenAI, mSPRT canary"]

    S1 --> S2A --> S2B --> S3 --> S4
    S4 -. "Prefix-cache misses, tail traces & drift -> holdout evals" .-> S1
```

---

## Target Archetype, SLOs, Key Metrics & Budget Formulas

**Operational Decision Contract:** Determine whether a candidate release answers held-out questions—with required supporting documents and valid output schema—within declared `TTFT` and final-answer deadlines. Freeze corpus, query labels, chunker, embeddings, index revision, top-k, reranker, model/weights, tokenizer, dtype/quantization, decoding/output limits, seeds where meaningful, and tool fixtures, including short/long prompts, no-answer cases, retrieval misses, tool delays, and cancellations.

| Metric Domain | Canonical ID(s) | Typical Production / CI Budget Template | Primary Measurement Mechanism |
| :--- | :--- | :--- | :--- |
| **LLM Streaming Latency & SLO Goodput** | `W10-M01`, `W10-M02`, `W10-M04`, `W10-F05` | Interactive `TTFT <= 500 ms` (first token-bearing event), `TPOT <= 40 ms` (`N_out >= 2`), **`max/p99 ITL <= 100 ms`** (or labeled inter-chunk); gate on joint **verified SLO Goodput** | `vllm bench serve` (`W10-T01`), `GuideLLM v0.9.0` (`W10-T07`), `NVIDIA AIPerf v0.14.0` (`W10-T08`) |
| **GPU Dense Roofline & Training `MFU`/`HFU`** | `W1-M08`, `W1-F02`, `W10-M06`, `W10-M09`, `W10-F03` | Dense H100 FP16 **`989.0 TFLOP/s`** (`295.22 FLOP/B`); H200 (`206.04 FLOP/B`); **`B200 SXM`** (`2,250 TFLOP/s` dense BF16, `281.25 FLOP/B`); exact attention `MFU` | `nsys`/`ncu` (`W1-T05`), `PyTorch Profiler v2.15.0`+`HTA` (`W10-T12`/`T13`), `ROCm/rocm-systems` `rocprofv3` (`W1-T07`) |
| **KV-Cache VRAM, Block Slack & Speculative Decoding** | `W10-M05`, `W10-M07`, `W10-F01`, `W2-F05`, `W10-F02` | Bounded KV-cache preemption & block-rounding slack; disable speculative draft when $\alpha \le c$ | `vLLM v0.35.0` / `SGLang v1.0.0` (`W10-T01`/`T02`), `W10-F01`/`W2-F05`/`W10-F02` |
| **RAG Filtered-ANN & Hybrid Pareto** | `W10-M11`, `W10-M12`, `W10-M13`, `W10-A07` | Non-dominated `(Recall@k, QPS, p99, $/QPS)` under `< 5%` filter selectivity & cold cache | `VectorDBBench` (`W10-T17`), `pgvector v1.0.0` (`W10-T24`), `vmtouch -e` (`W2-T19`) |
| **Multimodal & Speech (`VLM`/`ASR`/`TTS`)** | `V2 §6.5`, `D42` | Speech `RTF < 1.0` (`RTFx = 1/RTF > 1.0`); voice **`TTFA <= 200–300 ms`** (`voice-to-voice <= 500 ms`) | Explicit `{resolution_tier, image_count, text_tokens}` grids; `TTFF` Pareto |
| **Agentic Cost & Anti-Reward-Hacking** | `W10-M14`, `W10-M16`, `W10-F04`, `W10-A09` | Immutable prompt prefix (`> 90%` cache hit); `N >= 59` NI (`WCR2` banned); `M1`–`M5` meta-audits | Sealed salted holdouts, trusted `origin/main` guards (`W12-A10`) |
| **AI FinOps, Energy & Embodied `SCI`** | `W11-M04`, `W11-M06`, `W11-M08`, `W11-F02`, `W11-F03` | **`$/1M SLO-compliant tokens`**, **`J/1k verified tokens`**, multi-component GPU `SCI` | `NVML >= 10 s` (`W11-P07`), `Zeus` (`W11-T09`), `DCGM v4.7.0` (`W1-T06`) |

**Core Budget Formulas (incorporating `V3-CD02`, `V3-CD11`, `V3-MR01`, `V3-MR05`, `X1-D05`, `X1-D06`, `X3-23`):**
- **Exact `TTFT` / `TPOT` / `ITL` vs Joint-SLO Goodput (`W10-F05`, `D37`, `X3-23`):**
  $$\text{E2EL} = \text{TTFT} + \sum_{i=2}^{N_{\text{out}}} \text{ITL}_i = \text{TTFT} + (N_{\text{out}} - 1)\cdot \text{TPOT} \quad (N_{\text{out}} \ge 2)$$
  $$G_{\text{SLO}} = \frac{1}{W}\sum_{r=1}^{R}\mathbb{I}\!\left(\text{Quality}_r = \text{accepted} \wedge \text{TTFT}_r \le S_{\text{TTFT}} \wedge \text{TPOT}_r \le S_{\text{TPOT}} \wedge \max_i \text{ITL}_{r,i} \le S_{\text{ITL}}\right)$$
  Record client `TTFT` strictly to the first **token-bearing** output (excluding headers, empty SSE frames, or role-only deltas); label multi-token SSE intervals **inter-chunk latency** rather than `ITL`; exclude `N_out = 1` from `TPOT` (undefined $0/0$) and publish request weighting. A `100`-token response with `98` normal `15 ms` gaps plus `1` prefill-preemption stall of `480 ms` reports `TPOT = 19.70 ms/tok` (`50.8 tok/s`, seemingly healthy against a `40 ms` TPOT budget) while **`ITL p99 = 480.0 ms`** (`4.8×` stall breach). Always gate on joint **verified SLO Goodput** (`W10-A01`).
- **Dense GPU Roofline & Exact Long-Context `MFU` (`W1-F02`, `W10-F03`, `V3-CD11`, `X1-D06`):**
  Authoritative NVIDIA dense peaks are **`989.0 TFLOP/s` FP16/BF16** (`H100`/`H200`), **`1,979.0 TFLOP/s` FP8** (`H100`/`H200`), and **`2,250.0 TFLOP/s` dense BF16** (`B200 SXM`) — **never `2:4` sparse marketing numbers (`W10-A04`)**. Exact ridge points using **Peak Datasheet HBM BW** (measure empirical sustained HBM BW separately for Roofline plots): **$I^*_{\text{H100,FP16}} = 295.22\text{ FLOP/B}$** (`3.35 TB/s`), **$I^*_{\text{H200,FP16}} = 206.04\text{ FLOP/B}$** (`4.80 TB/s`), **$I^*_{\text{H200,FP8}} = 412.29\text{ FLOP/B}$**, and **$I^*_{\text{B200,BF16}} = 281.25\text{ FLOP/B}$** (`8.00 TB/s`). Single-token FP16 decode ($M=1, I \approx 1.0\text{ FLOP/B}$) is `> 200×` below ridge (strictly HBM-bound), while batched prefill ($M=512, I = 409.6$) saturates dense Tensor Cores. For long-context training ($s \gg d_{\text{model}}$), compute exact `MFU` with the quadratic attention term $(6ND_{\text{step}} + c_{\text{attn}} L B s^2 h) / (t_{\text{step}} G F_{\text{peak}})$ rather than `6ND` alone (`W10-F03`).
- **KV-Cache VRAM Concurrency (`W10-F01`) & PagedAttention Block Slack (`W2-F05`, `X1-D05`):**
  $k_{\text{tok}} = 2 L n_{\text{kv}} d_h b_{\text{kv}}$, $\text{KV}_{\text{logical}} = k_{\text{tok}} \sum_i S_i$, $\text{KV}_{\text{reserved}} = k_{\text{tok}} B_{\text{blk}} \sum_i \lceil S_i / B_{\text{blk}} \rceil$. On a Llama-3.1-70B-class model ($L=80, n_{\text{kv}}=8$ GQA, $d_h=128, S=8{,}192$), FP16 KV uses `320 KiB/tok` (`80 GiB` at `B=32`, capping `140 GiB` KV VRAM at **`B_max = 56`** vs `640 GiB` OOM under MHA); FP8 halves footprint to `40 GiB` (**`B_max = 112`**). Always account separately for PagedAttention block-rounding slack (e.g., `W2-F05`: `64 B/tok`, `512 B` logical vs `768 B` reserved = `256 B` unused slack on 4-slot blocks for lengths `[3, 5]`), sharding, prefix sharing, asymmetric K/V widths, quantization scales, and block-table metadata. For Prefill/Decode disaggregation (`W10-Q2`), transfer latency $S_{\text{KV}} / \text{BW}_{\text{link}}$ requires intra-node NVLink (`900 GB/s`) or `400 GbE`/NDR InfiniBand RDMA (`~50 GB/s` via `NIXL`).
- **Speculative Decoding Speedup & Validity Ceiling (`W10-F02`, applying `V3-MR01`):**
  $$\mathbb{E}[\text{tok/step}] = \begin{cases} \gamma + 1 & \alpha = 1 \\ \dfrac{1 - \alpha^{\gamma+1}}{1 - \alpha} & \alpha < 1 \end{cases}, \qquad S(\alpha, \gamma, c) = \frac{\mathbb{E}[\text{tok/step}]}{\gamma c + 1}$$
  At $\alpha = 0.80, c = 0.08$, integer optimum is $\gamma^* = 6$ (`2.67×`); whenever $\alpha \le c$, $S \le 1$ universally (`0.99×` slowdown at $\alpha = 0.07$). Constant target verification cost `1.0` holds strictly in the **memory-bandwidth-bound small-batch regime $B(\gamma + 1) \ll I_{\text{ridge}}$** (`V3-MR01`).
- **Multi-Turn Agentic Quadratic Inflation (`W10-F04`):** $C_{\text{in}}(T) = T P_0 + \frac{T(T-1)}{2}\Delta$. Over `T = 40` turns ($P_0 = 25\text{k}, \Delta = 2\text{k}$), cumulative input reaches **`2.56M` tokens** (`24.85×` unique tokens). An immutable prompt prefix yields `95.98%` cache hit rate (**`-85.37%` billable tokens** at $\rho_r = 0.10, \rho_w = 1.25$); a **single mid-session prefix mutation** at turn `21` imposes a **`+19.35%`** session cost penalty.
- **Stateful Spot GPU Training Checkpoint Renewal (`W11-F03`, applying `V3-CD02`):** Applies strictly to **stateful checkpointed batch / ML training jobs (`$/useful GPU-hour`)**, separating **unbilled** capacity-provisioning wait $T_{\text{wait}}$ (`$0/h`, cloud stops billing on termination) from **billed** VM checkpoint-restore time $T_{\text{restore}}$:
  $$\mathbb{E}[T_{\text{billed}}(T_c)] = \begin{cases} T_c + \delta_c & \lambda = 0 \\ \left(\dfrac{1}{\lambda} + T_{\text{restore}}\right)\!\left(e^{\lambda(T_c + \delta_c)} - 1\right) & \lambda > 0 \;\text{(preemption-free restore)} \\ \dfrac{1}{\lambda}\!\left(e^{\lambda(T_{\text{restore}} + T_c + \delta_c)} - 1\right) & \lambda > 0 \;\text{(preemption-vulnerable retry restore)} \end{cases}$$
  Always size checkpoint interval $T_c$ against interruption rate $\lambda$ (avoiding the coarse `T_c = 2 h` thrash cliff where Spot efficiency collapses to `0.3306` and exceeds On-Demand cost by `+5.9%`).
- **Multi-Component GPU `SCI` (`W11-F02`, applying `V3-MR05`):** On heterogeneous `8× H100` servers, single-resource vCPU ratios misallocate GPU embodied carbon `TE` — use component-decomposed **$M = \sum_i TE_i (TiR_i/EL_i)(RR_i/ToR_i)$** across CPU + GPU + RAM + NVMe with explicit software-boundary `PUE` scoping (`ISO/IEC 21031:2024`).

---

## Stage 1 — Local Developer Profiling & Microbenchmarking

- **Mandatory Top-Down GPU Training & Inference Triage (`V2 §3.2`, `V3-CD06`, `V3-CD08`, `X1-D10`):**
  1. **Step 1 — System Timeline FIRST:** Replay a single known-answer query through actual Python preprocessing, retrieval, model, and streaming client (confirming which physical device actually executed the graph). Run **`Nsight Systems` (`nsys 2026.6.1`, `W1-T05`)**, **`PyTorch Profiler v2.15.0` (`W10-T12`) + `HTA v0.6.1` (`W10-T13`)**, or **`ROCm/rocm-systems` (`therock-10.2`) `rocprofv3`** to partition step time into `{Compute Active, Exposed Communication (NCCL/NIXL), Exposed CPU/Dataloader Idle, Exposed H2D/D2H PCIe}`. **NEVER open `ncu` until Compute Active exceeds `> 60%`.** Note: standalone **`pytorch/kineto` was archived `2026-09-28`** and upstreamed into `pytorch/pytorch v2.15.0+`, `ROCm/rocprofiler-sdk` is archived at `rocm-7.2.4` (use `ROCm/rocm-systems`), and **`FSDP2`/`NCCL` distributed collective profiling is Linux-only** (`Windows = PARTIAL(local CPU/CUPTI only)`, `V3-CD06`). Always synchronize async device work explicitly before taking host timings: **`torch.cuda.Event` + `torch.cuda.synchronize()`** in PyTorch and **`jax.block_until_ready()`** in JAX (`X3 §6.2`).
  2. **Step 2 — If CPU / Dataloader Idle Dominates:** Profile Python with **`Tachyon`** (`PEP 799`, `1 kHz` default / `1 MHz` max, `W6-T17`), **`Scalene v2.4.0`** (`W6-T14`, Python vs C vs GPU copy-volume split; **`Scalene 2.0+` supports full Windows memory profiling**, `X2-D33`; exact overhead `[UNVERIFIED — MEMORY]` `~10–35%`), **`Memray v1.21.0`** (`W6-T13`, Linux/macOS only), `pyperf v2.11.0` (`W6-T10`), and `-X importtime`. If wrapping serving behind Python web APIs, run the `FastAPI`/`Django` probes in [Backend, Distributed & Edge §1](../07-frameworks/backend-distributed-edge.md#13-single-variable-framework-diagnostic-probes-evidenceframework-probesjson). **Ban `fork` in PyTorch `DataLoader` workers** (`W6-F03`: touching `5%` of preloaded Python objects dirties `79.81%` of `4 KiB` pages [`80.63%` hypergeometric], blowing up RAM `7.38×`–`7.45×` across 8 workers) — mandate **`spawn`/`forkserver`** + Arrow `PyCapsule` zero-copy (`W6-P14`), **`gc.disable()` + barrier-synchronized `gc.collect()`** across ranks (noting **`CPython 3.14.5` reverted incremental GC**, `W6-A05`; **`PEP 744` JIT frozen `2026-06-05`** & `PEP 836` withdrawn `2026-10-19` while `v3.16.0a2`/`main` still retain `Python/jit.c`; `pymalloc` `16 KiB` pools since `v3.10.0+` under `WITH_PYMALLOC_RADIX_TREE`; `PYTHONMALLOC=malloc` ignored on free-threaded `3.14t`), `PyO3 0.30.1` (`py.detach()` on kernels `> 5 µs`), `pin_memory=True` + `non_blocking=True`, and `torch.compile` / CUDA Graphs (`W10-A05`).
  3. **Step 3 — If Exposed Communication Dominates:** Audit `NVLink`/`PCIe`/RDMA topology (`W1-M12`), overlap collectives via `FSDP2`/`Megatron-Core` (`W10-T15`) or `Sarathi` chunked prefill (`W10-P05`), and eliminate rank stragglers (`W10-M10`).
  4. **Step 4 — Only When Compute Active Dominates (`> 60%`):** Profile top kernels in **`Nsight Compute` (`ncu 2026.4.1`, `W1-T05`)** or **`rocprofv3`** (`SQ_LDS_BANK_CONFLICT` counts stalled cycles, not NVIDIA conflict cardinality, `X1-D10`) on an exclusive non-MPS GPU (`W1-A07`, never trusting standalone CUPTI PC sampling as a fixed `< 5%` overhead) against dense Roofline (`W1-F02`, `W1-F04` register-granularity occupancy cliffs).
- **RAG & Vector Inner Loop:** Run PostgreSQL `EXPLAIN (ANALYZE, BUFFERS)` on **`pgvector v1.0.0`** (`W10-T24`) verifying HNSW index scans, **`SET hnsw.iterative_scan = relaxed_order`** for `< 5%` filter selectivity (`W10-A07`), and `vmtouch -e` (`W2-T19`) to evict warm OS page cache before benchmarking disk-backed `DiskANN`/`Qdrant v1.20.3`/`LanceDB` (`W10-Q2`). When using **`Postgres MCP Pro`** (`W10-T29`), strictly bind a `restricted` read-only role (`D11`).

---

## Stage 2a — PR-Blocking Deterministic Gates (Shared CPU-Only CI Runners)

Keep every PR fast (`< 5 min`, `$0` GPU burn) via deterministic CPU-only checks (`W12-Q5`):
1. **Schema, Retrieval, Tool-Call & Stochastic Oracle Discipline (`X3 §6.2`):** Replay recorded wire cassettes (`body-digest` stubs) asserting schema validity, expected fixture retrieval IDs, tool calls/arguments, final side effects, and **byte-identical system/tool prompt prefixes** across multi-turn trajectories (preventing accidental `+19.35%` prefix-cache invalidation, `W10-F04`). **Stochastic Oracle Rule:** Never apply exact text-equality assertions to open-ended stochastic model outputs—preserve task-appropriate quality tolerances on held-out suites while failing empty streams, unsupported citations, or truncated answers immediately.
2. **Deterministic `CountedWork` & Memory Ceilings:** Cap repeated retrievals, tool-call fan-out, token counts under a fixed tokenizer/fixture, document copies per accepted answer, and Python allocation budgets via `pytest-memray` (`W6-T13`).
3. **Anti-Tampering Trusted-Base CI Guards (`W12-A10`, `W10-A09`):** Execute every evaluation and gate script from **trusted `origin/main`** (`git archive origin/main scripts/` into `$RUNNER_TEMP`) so autonomous optimization agents cannot weaken assertions or tolerances (`METR 25%` reward-hacking defense).

---

## Stage 2b — Quiet Dedicated GPU Serving Gate (Decoupled Cadence `W12-Q5`)

- **Serving / Engine PRs (kernels, scheduler, batcher — NO weight, quantization, or prompt changes):** Run the **Serving SLO Goodput gate ONLY** plus **fixed greedy (`T = 0`) output hash parity** verifying zero numerical drift (`0` extra quality-eval GPU cost, `W12-Q5`). First drive a **trivial streamer** to rule out client/driver saturation before attributing chunk stalls to the serving engine (`X3 §6.2`).
- **Open-Loop Serving Benchmark Command (`W10-T01`, `W10-T07`, `W10-T08`, `W10-T09`):**
  ```bash
  # Open-loop Poisson arrival sweep with unique cache-busting prefixes & non-constant lengths
  vllm bench serve --model meta-llama/Llama-3.1-70B-Instruct --dataset-name sharegpt \
    --request-rate 8.0 --burstiness 1.0 --num-prompts 500 --save-result
  # Alternatives: GuideLLM v0.9.0 (Apache-2.0), NVIDIA AIPerf v0.14.0 (replaces deprecated genai-perf),
  # MLPerf LoadGen Server scenario (GitHub v5.1.1 2025-10-28; PyPI mlcommons-loadgen 6.0.17 2026-07-24)
  ```
  **Mandatory Guards (`W10-A02`, `W10-A03`, `V3-CD06`):** Compare independently initialized serving blocks on the same GPU model/partition, clocks/power policy, driver, worker count, and cache state; counterbalance model/build order; ban fixed-concurrency closed loops and constant prompt lengths; bust prefix caches unless explicitly measuring prefix-cache hit rates; attest physical GPU passthrough / NVIDIA or ROCm Container Toolkit (`PARTIAL` on Cloud VMs & K8s per `V3-CD06`); track `SLO Goodput` in `Conbench` (`W12-T10`) / **`Apache Otava 0.8.1-incubating`** (`W12-T01`) + `FACF` bisect. Use scale-invariant $t$-e-processes / empirical-Bernstein CS (not known-$\sigma$ `mSPRT`) if early-stopping small-$n$ blocks (`V3-MR03`).
- **License Audit Flags (`V1 §5`, `X3-12`):** `vLLM v0.35.0`, `SGLang v1.0.0`, `Qdrant v1.20.3`, `Milvus v3.0.7`, `text-embeddings-inference v1.10.1` are pure `Apache-2.0`; **`NVIDIA/TensorRT-LLM v1.3.0`** (`W10-T03`) has `7` proprietary kernel/cubin dirs under NVIDIA Software License Agreement; **`NVIDIA/cutlass v4.9.0`** (`W10-T11`) is **`BSD-3-Clause` C++ core + proprietary NVIDIA EULA on `python/CuTeDSL`** + `CC-BY-4.0 AND Apache-2.0` on `skills/cute-dsl-deprecation-migration` (`MIXED-LICENSE`); **`Weaviate v1.41.2`** (`W10-T23`) is `BSD-3-Clause` outside `wl/` and proprietary inside `wl/`.

---

## Stage 3 — Model/Quant/Prompt Coupled Quality NI + Pareto, Soak & Unit Economics

- **Coupled Quality NI + Serving/Vector Pareto (`W12-Q5`, `W3-Q6`, `W3-F09`, `W3-F14`):** Triggered automatically on ANY weight, quantization (`FP8`/`INT4`/`FP4`), KV-compression, retrieval, or prompt PR:
  1. **Quality Non-Inferiority Gate:** Evaluate candidate vs cached baseline outputs (**`-50%` GPU CI spend**) on a sealed, salted held-out eval suite of **$N \ge 59$ tasks** (exact boundary-null floor $(1 - 0.05)^N \le 0.05$, **`WCR2` strictly banned**, using `CR2-t + V_NI` or Rogan–Gladen calibrated paired NI under judge scoring, `W3-A14`) plus `M1`–`M5` sham/spike meta-audits (`W10-A09`). Reject any serving gain that fails the predeclared quality margin.
  2. **Non-Convex Pareto Frontier (`W3-F14`, `W10-M08`):** Among variants clearing Quality NI, plot the non-dominated frontier over `(TTFT p99, ITL/inter-chunk p99, SLO Goodput, $/1M SLO-compliant tokens, VRAM)` for LLMs, `(Recall@k, QPS, p99, $/QPS)` for RAG (`VectorDBBench` `W10-T17` + cold `vmtouch -e`), or `(FID/CLIP NI, Steps, TTFF, $/image)` / `(WER NI, RTF, TTFA)` for Multimodal/Speech (`V2 §6.5`). Never collapse via linear weighted sums (`W3-A18`).
- **Pre-Release Disaggregation, RAG & Agentic Chaos Soak:** Sweep **arrival rate × context length** jointly; hold at the knee, spike, and restore demand to observe backlog drain. Inject delayed retrieval/tool responses, client cancellations, KV-cache preemption cliffs, `pgvector` dead-tuple upsert bloat (`VACUUM` / Postgres `19.0` `REPACK (CONCURRENTLY)`), and upstream provider rate-limit/timeout failover for multi-agent graphs. If chunks stall while device timelines stay healthy, inspect Python/transport backpressure and verify with a trivial streamer.
- **Mandatory Energy, Remote-API Wall & Unit-Economics Gate (`W11-Q6`, `W11-Q7`, `V3-CD02`, `V3-MR05`, `X3 §6.2`):** Report **`$/1M SLO-compliant tokens`** (using fixed stateful Spot renewal `V3-CD02` for training jobs), **`J/1k verified tokens`** measured via **cumulative `NVML` energy counters over `>= 10 s` windows** (`W11-P07` — never instantaneous `NVML` power samples `W11-A02`) or **`Zeus`** (`W11-T09` — noting `zeus[apple]` uses unprivileged model-based `IOReport` with no discrete GPU), and **multi-component GPU `SCI`** (`V3-MR05`). **Remote Model API Wall:** When calling hosted third-party endpoints, client clocks, billed token usage, and errors are observable while GPU occupancy, batching, KV reservation, and physical energy remain hidden — record missing device fields as unavailable, never `0`.

---

## Stage 4 — Production Observability, GPU Fleet Telemetry & OTel GenAI

- **GPU & Serving Telemetry (`V3-CD05`):** Deploy **`NVIDIA DCGM v4.7.0`** (`W1-T06`, `PARTIAL(requires privileged host DaemonSet / NVIDIA GPU Operator)` on K8s) for SM occupancy, HBM bandwidth, NVLink/RDMA, throttle reasons, and `1 Hz` cumulative energy; export serving `TTFT`/`ITL` (or labeled inter-chunk) **Prometheus Native Histograms + Exemplars** (`W11-M13`), KV-cache logical vs reserved block utilization `%`, preemption rate, and prefix-cache hit ratio.
- **OTel GenAI Tracing & Canaries:** Instrument multi-step RAG and agent loops with **OTel GenAI Semantic Conventions** segmented by privacy-preserving strata (context length, route, index/model revision, tool use, device class), tracking accepted, late, refused, and quality-rejected answers, per-trajectory token inflation (`W10-F04`), `$/goodput`, and sampled online quality drift. Gate production model/engine rollouts with `Argo Rollouts` + anytime-valid **`mSPRT`** (`W11-P15`) and multi-window burn-rate SLOs (`W11-F04`), confirming fixes with unprofiled held-out replays.

---

## Anti-Patterns & Traps Specific to `BP-07`

| Crime ID | Failure Mode | Binding Remedy |
| :--- | :--- | :--- |
| `W10-A01` / `W10-F05` / `X3-23` | Gating on `TPOT` (`19.7 ms/tok`), labeling multi-token chunks as `ITL`, or computing `TPOT` at `N_out = 1` | Gate on joint verified **SLO Goodput**; end `TTFT` at first token-bearing event; label chunks as inter-chunk; exclude `N_out = 1` from `TPOT` |
| `W10-A02` / `W10-A03` | Benchmarking LLMs with fixed-concurrency closed loops, constant prompts, or hot prefix caches | Use open-loop Poisson/trace `vllm bench serve`/`GuideLLM`/`AIPerf` with unique cache-busting prefixes + trivial-streamer check |
| `W10-A04` / `V3-CD11` / `X1-D06` | Using `2:4` sparse specs, mislabeling peak datasheet HBM BW as sustained, or omitting quadratic attention at long context | Anchor to dense `989.0` (H100/H200) / `2,250` (B200) TFLOP/s; measure sustained HBM BW empirically; include $c_{\text{attn}} L B s^2 h$ |
| `W6-A08` / `W6-F03` | Using `fork` in Python `DataLoader` (`7.38×`–`7.45×` CoW blowup), unsynchronized GC stalls, or un-awaited JAX/CUDA timers | Use `spawn`/`forkserver` + Arrow `PyCapsule` + barrier `gc.collect()` + `torch.cuda.synchronize()` / `jax.block_until_ready()` |
| `V3-CD08` / `V3-CD06` / `X3-12` | Recommending archived `pytorch/kineto` (`2026-09-28`), `FSDP2`/`NCCL` on Windows, or pure `BSD-3-Clause` on `CUTLASS` | Use `PyTorch Profiler v2.15.0+` + `HTA` on Linux; flag `NVIDIA CUTLASS` `python/CuTeDSL` proprietary EULA (`MIXED-LICENSE`) |
| `W10-A07` | Benchmarking filtered-ANN without `hnsw.iterative_scan` or with warm OS page cache | Enable `pgvector v1.0.0` `hnsw.iterative_scan = relaxed_order` and run `vmtouch -e` before disk ANN trials |
| `W10-A09` / `W10-A10` | Running NI evals with `N < 59` or `WCR2`, exact text-equality on stochastic outputs, or editable eval scripts | Enforce `N >= 59`, ban `WCR2`, run guards from trusted `origin/main`, use task-appropriate stochastic rubrics |
| `W11-A02` / `V3-CD02` | Reading instantaneous `NVML` power on short kernels or billing unbilled Spot wait $T_{\text{wait}}$ | Integrate cumulative `NVML` energy over `>= 10 s` (`Zeus`); separate unbilled $T_{\text{wait}}$ from billed $T_{\text{restore}}$ |

---

### Cross-Links

- **Layer Deep-Dives:** [AI & LLM Serving](../07-frameworks/ai-llm-serving.md) · [GPU, NPU, Graphics & AI](../03-gpu-npu-graphics-ai.md) · [Dynamic & Scripting](../06-languages/dynamic-scripting.md)
- **Supporting Topics:** [Methodology & Statistics](../05-scientific-methodology-and-statistics.md) · [Memory, OS, I/O, Network & Energy](../04-memory-caches-os-io-network-energy.md) · [Industrial Case Studies & Agentic Perf](../10-industrial-case-studies-and-agentic-perf.md) · [Verification Ledger](../12-verification-ledger-and-cross-model-protocol.md)
- **Sibling Blueprints:** [Systems & Async APIs (`BP-01`/`02`)](./rust-apps.md) · [Node/TS & Scripting (`BP-03`)](./node-ts-apps.md) · [Full-Stack Web (`BP-04`)](./fullstack-web.md) · [Desktop, Mobile & Games (`BP-05`/`06`/`09`)](./desktop-mobile.md) · [Databases & Distributed (`BP-08`)](./databases-distributed.md)
