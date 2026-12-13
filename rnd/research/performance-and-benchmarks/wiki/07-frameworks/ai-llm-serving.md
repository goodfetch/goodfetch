[← Wiki Index](../index.md) | [Previous: Databases, Storage & Data](./databases-storage-data.md) | [Next: BP-01 & BP-02: Rust Apps](../08-e2e-app-blueprints/rust-apps.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

# AI, LLM Serving, Training, RAG, Vector DBs, Multimodal & Agentic Systems

> **Quick Navigation & Key Takeaways**
> - **LLM Streaming Metric Guards (`X3-23`):** `TTFT` ends strictly at the first **token-bearing** output (excluding HTTP headers, empty SSE frames, or role-only deltas); multi-token SSE chunks MUST be labeled **inter-chunk latency** rather than `ITL`; **`TPOT` is undefined for `N_out = 1`** and requires explicit request-weighting disclosure; gate on **joint quality + latency SLO Goodput**, never raw `tok/s` or `TPOT` alone (`W10-F05`).
> - **Dense Roofline & KV-Cache Block Slack (`X1-D05`, `X1-D06`):** Ban `2:4` structured-sparsity peaks; anchor to dense Tensor Core peaks (`H100` `989.0 TFLOP/s` / `3.35 TB/s` peak datasheet HBM = `295.22 FLOP/B`, `H200` `206.04 FLOP/B`, **`B200 SXM` `2,250 TFLOP/s` dense BF16 / `8.0 TB/s` peak datasheet HBM3e = `281.25 FLOP/B`**) and measure sustained HBM bandwidth empirically. Combine `W10-F01` Llama-3.1-70B GQA/FP8 sizing with `W2-F05` PagedAttention block-rounding slack (`64 B/tok`, `512 B` logical vs `768 B` reserved = `256 B` unused tail slack).
> - **Critical 2026 License & Archival Catches (`X3-12`, `X1-D10`):** **`NVIDIA CUTLASS v4.9.0`** is `MIXED-LICENSE` (`BSD-3-Clause` C++ core + **proprietary NVIDIA EULA on `python/CuTeDSL`** + `CC-BY-4.0 AND Apache-2.0` on `skills/cute-dsl-deprecation-migration`); **`TensorRT-LLM v1.3.0`** carries `7` proprietary GPU kernel/cubin dirs; **`pytorch/kineto`** was archived `2026-09-28` into `pytorch/pytorch v2.15.0`; **`genai-perf`** is deprecated → **`NVIDIA AIPerf v0.14.0`**; **`OpenAI Triton v3.9.0`** has no upstream Windows support.
> - **Async & Remote-API Walls:** Synchronize GPU streams explicitly (`torch.cuda.Event` + `torch.cuda.synchronize()`; **`JAX` `block_until_ready()`**); remote hosted model APIs expose client clocks/usage/errors while hiding GPU utilization, batching, KV blocks, and energy (record missing fields distinctly from `0`).
> - **Sections:** [§1 LLM Inference & Training](#1-llm-inference-serving-metrology) · [§2 RAG, Embeddings & Vector DBs](#2-rag-embeddings--vector-database-benchmarking-w10-m11w10-m13-w10-a06-w10-a07) · [§3 Multimodal & Speech](#3-multimodal-vlm-diffusion--real-time-speech-v2-65-d42) · [§4 Agentic Perf & OTel GenAI](#4-agentic-runtime-performance--otel-genai-observability-w10-m14-w10-m15-w10-a08-w10-f04) · [§5 Tooling Support Matrix & Retirements](#5-ai-llm--on-device-ml-tooling-support-matrix-v3-cd06--v3-cd11-reconciled)

AI systems metrology spans five coupled workloads: streaming LLM inference serving, distributed ML training, RAG and filtered vector retrieval, multimodal/speech/diffusion generation, and multi-turn agentic runtimes. Freeze model/weights, tokenizer, dtype/quantization, decoding policy, prompt and output-length distributions, corpus/index, retrieval policy, and acceptance oracle before tuning—a faster answer with weaker evidence or truncated output changes the task.

---

## 1. LLM Inference Serving Metrology

### Streaming Latency Taxonomy, Operational Guards & Joint-SLO Goodput (`W10-M01`–`W10-M04`, `W10-A01`, `W10-F05`, `X3-23`)

For a streaming request producing $N_{\text{out}} \ge 2$ individually observed tokens at client timestamps $t_1, \dots, t_{N_{\text{out}}}$:

$$\text{ITL}_i = t_i - t_{i-1}, \qquad \text{TPOT} = \frac{t_{N_{\text{out}}} - t_1}{N_{\text{out}} - 1} = \frac{1}{N_{\text{out}} - 1}\sum_{i=2}^{N_{\text{out}}} \text{ITL}_i, \qquad \text{E2EL} = \text{TTFT} + (N_{\text{out}} - 1)\cdot \text{TPOT}$$

$$G_{\text{SLO}} = \frac{1}{W}\sum_{r=1}^{R}\mathbb{I}\!\left(\text{Quality}_r = \text{accepted} \;\wedge\; \text{TTFT}_r \le S_{\text{TTFT}} \;\wedge\; \text{TPOT}_r \le S_{\text{TPOT}} \;\wedge\; \max_i \text{ITL}_{r,i} \le S_{\text{ITL}}\right)$$

**Three Mandatory Client-Clock & Denominator Guards (`X3-23`):**
1. **`TTFT` Token-Bearing End Boundary:** `TTFT` runs from the declared client start (scheduled or actual, labeled) strictly to the **first token-bearing output event**—HTTP response headers, empty SSE keep-alive frames, and role-only JSON deltas do NOT terminate `TTFT`. Server prefill timing excludes client queueing and network transport.
2. **Inter-Chunk vs Inter-Token Latency (`ITL`):** When SSE or transport chunking coalesces multiple tokens into one frame, **label the measured gap *inter-chunk latency*** rather than `ITL`; recovering true per-token `ITL` requires single-token streaming visibility or finer instrumentation.
3. **`TPOT` `N_out = 1` Singularity & Request Weighting:** Because the denominator is $N_{\text{out}} - 1$, **`TPOT` is mathematically undefined for single-token outputs (`N_out = 1`)**—exclude `N_out < 2` requests from `TPOT` with an explicit count and declare whether aggregate `TPOT` is request-weighted or token-weighted.
- **Why `TPOT` Masks Stalls (`W10-F05` Part 1):** `TPOT` is a per-request *mean* that hides catastrophic mid-stream freezes from monolithic prefill preemption or KV swapping. On a `100`-token response (`TTFT = 250 ms`, `98` normal gaps at `15 ms`, plus `1` preemption stall of `480 ms`): `E2EL = 2,200.0 ms`, and **`TPOT = 19.70 ms/tok`** (`50.77 tok/s`, comfortably within a `<= 40 ms` SLO), yet nearest-rank **`ITL p99 = max ITL = 480.0 ms`** (`4.8×` over a `100 ms` stall SLO).
- **Why Raw `tok/s` and Latency-Only Goodput Overstate Capacity (`W10-F05` Part 2):** Across `10` requests in $W = 2.0\text{ s}$ (`5.0 req/s` raw throughput; SLOs `TTFT <= 500 ms`, `TPOT <= 40 ms`, `max ITL <= 100 ms`), `80%` satisfy `TTFT` alone and `80%` satisfy `TPOT` alone, yet dual-SLO goodput is **`3.5 req/s` (`70%`)** and strict triple-SLO goodput drops to **`3.0 req/s` (`60%`)**. Furthermore, vLLM's built-in goodput enforces latency SLOs only—always pair with a **frozen quality acceptance oracle**, emitting separate counters for raw offered, admitted, cancelled, errored, timed-out, empty, and quality-rejected requests under **open-loop Poisson or trace-replayed arrivals** with empirical `(S_in, N_out)` distributions (`W10-A03`).

### Prefill vs Decode Roofline Dichotomy, KV-Cache Sizing & PagedAttention Block Slack (`W10-M05`, `W10-M06`, `W10-F01`, `W2-F05`, `X1-D05`, `X1-D06`)

Dense linear-layer **Prefill** processes $B_{\text{tok}}$ prompt tokens in parallel ($\text{AI}_{\text{prefill}} \approx 2 B_{\text{tok}} / b_w$) and becomes **compute-bound** once $B_{\text{tok}} \gtrsim \frac{b_w}{2} I_{\text{ridge}}$. Conversely, **Decode** streams the entire model weights and KV cache per step for `1` output token per request ($\text{AI}_{\text{decode}} \approx 2 B / b_w$, i.e., **`AI_decode ≈ B`** in BF16/FP16), making small-to-medium-batch decode strictly **HBM-bandwidth-bound**.

- **Authoritative Dense Peak Ridge Points (`V3-CD11`, `X1-D06` — banning `2:4` structured-sparsity specs; HBM values below are *Peak Datasheet HBM BW*, distinct from empirically measured STREAM/BabelStream sustained BW):**
  - **NVIDIA H100 SXM5 (BF16/FP16 dense):** **`989.0 TFLOP/s`** / `3.35 TB/s` peak datasheet HBM3 -> **`I_ridge = 295.22 FLOP/B`**.
  - **NVIDIA H200 SXM (BF16/FP16 dense):** **`989.0 TFLOP/s`** / `4.80 TB/s` peak datasheet HBM3e -> **`I_ridge = 206.04 FLOP/B`**.
  - **NVIDIA B200 SXM (BF16 dense — half of `4,500` sparse):** **`2,250.0 TFLOP/s`** / `8.00 TB/s` peak datasheet HBM3e -> **`I_ridge = 281.25 FLOP/B`**.
- **Logical KV-Cache Sizing (`W10-F01`) & PagedAttention Block-Rounding Slack (`W2-F05`, `X1-D05`):** For $L$ layers, $n_{\text{kv}}$ KV heads, head dim $d_h$, precision $b_{\text{kv}}$ bytes (`2` FP16/BF16, `1` FP8/INT8), block size $B_{\text{blk}}$ tokens, and active request sequence lengths $\{S_i\}$:
  $$k_{\text{tok}} = 2 \cdot L \cdot n_{\text{kv}} \cdot d_h \cdot b_{\text{kv}}, \qquad \text{KV}_{\text{logical}} = k_{\text{tok}}\sum_i S_i, \qquad \text{KV}_{\text{reserved}} = k_{\text{tok}} \cdot B_{\text{blk}} \sum_i \left\lceil \frac{S_i}{B_{\text{blk}}} \right\rceil$$
  1. **Llama-3.1-70B-class Model (`W10-F01`):** $L = 80$, $n_q = 64$, $n_{\text{kv}} = 8$ GQA, $d_h = 128$, $S = 8{,}192$, $B = 32$: GQA FP16 uses **`320.0 KiB/tok`** (`2.50 GiB/seq`) = **`80.0 GiB`** (vs **`640.0 GiB`** MHA — `8.0×` larger), while GQA FP8 uses **`40.0 GiB`**, doubling max concurrency on a `140 GiB` KV pool from **`B_max = 56` (FP16)** to **`B_max = 112` (FP8)**. DeepSeek-V2 Multi-Head Latent Attention (`MLA`) replaces $2 n_{\text{kv}} d_h$ with $(d_c + d_h^R)$.
  2. **PagedAttention Physical Block Slack (`W2-F05`, corrected):** On a minimal 2-layer, 2-KV-head, $d_h = 4$, FP16 (`2 B`) fixture with `4`-token blocks ($B_{\text{blk}} = 4$) and two active requests of lengths `[3, 5]`: per-token payload $k_{\text{tok}} = \mathbf{64\text{ B/tok}}$, logical KV payload $= 8 \times 64 = \mathbf{512\text{ B}}$, physical reserved blocks $= (\lceil 3/4 \rceil + \lceil 5/4 \rceil) \times 4 \times 64 = (1 + 2) \times 256 = \mathbf{768\text{ B}}$, leaving **`256 B` (`33.33%`) unused tail-block slack**. In production engines, physical VRAM further diverges from $k_{\text{tok}}$ due to tensor/pipeline sharding, prefix-block sharing, asymmetric K/V widths, quantization scales, and block-table metadata.

```python
import math

def kv_cache_accounting(layers: int, n_kv: int, d_h: int, b_kv: int, seq_lens: list[int], block_size: int) -> dict:
    """Reconciled W10-F01 logical sizing + W2-F05 PagedAttention block-rounding slack."""
    k_tok = 2 * layers * n_kv * d_h * b_kv
    logical_bytes = k_tok * sum(seq_lens)
    reserved_blocks = sum(math.ceil(s / block_size) for s in seq_lens)
    reserved_bytes = k_tok * block_size * reserved_blocks
    return {
        "bytes_per_tok": k_tok,
        "logical_bytes": logical_bytes,
        "reserved_bytes": reserved_bytes,
        "slack_bytes": reserved_bytes - logical_bytes,
    }

# W2-F05 corrected block-slack witness
w2 = kv_cache_accounting(layers=2, n_kv=2, d_h=4, b_kv=2, seq_lens=[3, 5], block_size=4)
assert w2 == {"bytes_per_tok": 64, "logical_bytes": 512, "reserved_bytes": 768, "slack_bytes": 256}

# W10-F01 Llama-3.1-70B GQA FP16 sizing (exact 320 KiB/tok, 80 GiB for B=32, S=8192)
w10 = kv_cache_accounting(layers=80, n_kv=8, d_h=128, b_kv=2, seq_lens=[8192] * 32, block_size=16)
assert w10["bytes_per_tok"] == 320 * 1024
assert w10["logical_bytes"] == 80 * (1024**3)
assert (140 * 1024**3) // (w10["bytes_per_tok"] * 8192) == 56  # B_max FP16
```

### Core Serving Mechanisms & Cache-Busting Guard

- **`PagedAttention` (`W10-P02`, SOSP '23):** Splits KV caches into non-contiguous blocks, cutting memory fragmentation from `60%–80%` down to `< 4%`.
- **`RadixAttention` & Automatic Prefix Caching (`W10-P03`, NeurIPS '24; `W10-A02`):** `SGLang` LRU radix trees match arbitrary token-level shared prefixes; `vLLM` `APC` hashes fixed blocks. **Cache-Busting Benchmark Guard (`W10-A02`):** Because prefix caching is ON by default, replaying identical prompts or overlapping warmup pools turns prefill benchmarks into `5×–20×` artificially fast cache hits. Explicitly separate **cold-prefill tests** (`--no-enable-prefix-caching` or unique random prefixes + disjoint warmup) from **prefix-reuse tests** (logging `prefix_cache_hits / prefix_cache_queries`).
- **Continuous Batching (`Orca`, `W10-P01`) & Chunked Prefill (`Sarathi-Serve`, `W10-P05`):** Iteration-level scheduling eliminates static-batch EOS padding (`36.9×` over static batching); `Sarathi-Serve` splits long prefills into chunks interleaved with decode to stop `ITL` generation stalls (`2.6×–5.6×` SLO goodput lift).
- **Disaggregated Prefill / Decode (`DistServe` `W10-P04`, `NVIDIA Dynamo v1.7.1` `W10-T06`, `V2 W10-Q2`):** Physically separates compute-bound prefill pools from bandwidth-bound decode pools. Per-request KV transfer time $t_{\text{xfer}} = S_{\text{KV}} / \text{BW}_{\text{link}}$ must satisfy $t_{\text{xfer}} \ll \text{TTFT}_{\text{SLO}} - t_{\text{prefill}}$ — viable over intra-node **NVLink (`900 GB/s`)** or **`400 GbE` / NDR InfiniBand RDMA (`~50 GB/s`)** via `NIXL`, but **infeasible over standard `25 Gbps` VPC Ethernet** where a `100 MB` KV transfer adds `> 32 ms`.

### Speculative Decoding (`W10-M07`, `W10-P06`, `W10-F02` + `V3-MR01` / `V3-FA07`)

Given draft length $\gamma \in \mathbb{Z}^+$, per-token acceptance probability $\alpha \in [0, 1]$, and draft-to-target step ratio $c = t_{\text{draft}} / t_{\text{target}}$ (`Leviathan et al.`, ICML 2023; extensions `Medusa` & `EAGLE`), include the exact piecewise $\alpha = 1$ branch (`V3-MR01`) so evaluation never hits `0/0`:

$$\mathbb{E}[\text{tokens/step}] = \begin{cases} \gamma + 1 & \text{if } \alpha = 1 \\ \dfrac{1 - \alpha^{\gamma+1}}{1 - \alpha} & \text{if } 0 \le \alpha < 1 \end{cases}, \qquad S(\alpha, \gamma, c) = \frac{\mathbb{E}[\text{tokens/step}]}{\gamma c + 1}$$

- **Validity Ceiling (`V3-MR01`):** Constant `1.0` target verification cost holds **strictly in the HBM-bandwidth-bound small-batch regime $B(\gamma + 1) \ll I_{\text{ridge}}$**. Once high concurrency pushes $B(\gamma + 1)$ toward the compute ridge (`295.22` on H100 FP16), parallel verification of $\gamma + 1$ tokens turns compute-bound and degrades latency.
- **Universal Break-Even (`V3-FA07`):** Because $\sum_{k=0}^\gamma \alpha^k \le 1 + \gamma \alpha$, whenever **$\alpha \le c$**, **$S(\alpha, \gamma, c) \le 1$ for all $\gamma \ge 1$** (strictly $< 1$ for $\alpha < c$), requiring dynamic disablement under low-acceptance workloads.
- **Worked Verification (`W10-F02`):** At $\alpha = 0.80, c = 0.08$: global integer optimum is **$\gamma^* = 6$** ($\mathbb{E}[\text{tok/step}] = 3.9514$, **$S = 2.6699\times$**), declining to $2.6674\times$ at $\gamma = 7$ and $2.4108\times$ at $\gamma = 12$. At $\alpha = 0.07 < c = 0.08$, max speedup across all $\gamma \ge 1$ is **$0.9907\times < 1.0$** (net slowdown).

### Quantization Pareto Coupled with `N >= 59` Quality Non-Inferiority (`W10-M08`, `W10-P08`, `V2 W3-Q6 / W12-Q5`)

Evaluate `BF16`, native Hopper/Blackwell `FP8` (`W8A8`), `INT8` (`SmoothQuant`), `INT4` weight-only (`W4A16` `AWQ`/`GPTQ`/Marlin — accelerates low-batch decode but can slow compute-bound prefill via dequantization ALU cost), `GGUF`, and `FP4` under a **two-gate coupled Pareto protocol**:
1. **Quality Non-Inferiority (`NI`) Gate:** On any weight, quantization, KV-compression, or prompt change, evaluate against baseline on a sealed disjoint holdout of **$N \ge 59$** items (exact boundary-null floor $(1 - 0.05)^N \le 0.05$, banning `WCR2`, requiring `CR2-t + V_NI` or Rogan–Gladen calibrated paired NI under LLM judges; [Methodology & Statistics](../05-scientific-methodology-and-statistics.md)). Cache baseline outputs to cut GPU CI spend by `-50%`; pure serving-engine PRs without weight/prompt edits verify greedy `T = 0` output hash equality at `0` extra eval cost (whereas open-ended stochastic outputs must never use exact text-equality oracles).
2. **Serving Pareto Frontier:** Among variants satisfying Quality NI, select non-dominated operating points over `(TTFT p99, ITL p99, SLO Goodput, $/1M tok, VRAM)`.

### ML Training Metrology, Async Synchronization & Distributed Profiling (`W10-M09`, `W10-M10`, `W10-F03`, `V2 §3.2`)

- **`MFU` vs `HFU` & Long-Context `6ND` Drift (`W10-A04`, `W10-F03`):** Never confuse `HFU` (includes gradient-checkpointing recomputation: `+13.87 pp` above non-causal `MFU` in `W10-F03`, PaLM JMLR 2023) with `MFU`, and never drop the quadratic attention term $c_{\text{attn}} L B s^2 h$ at long context. On a dense `70B` Transformer (`128× H100` `989.0 TFLOP/s` dense BF16, `2M` tok/step): at `s = 4,096`, `MFU_6ND = 38.65%` vs causal-exact `40.14%`; at **`s = 65,536`**, `MFU_6ND` drops to **`23.19%`** while true causal-exact `MFU` is **`37.42%`** (a **`14.23 pp`** gap because causal attention is `38.03%` of FLOPs).
- **Top-Down GPU Triage & Async Dispatch Discipline (`V2 §3.2`, `X3-24`):** Always capture a multi-rank timeline first via **`PyTorch Profiler` (`v2.15.0`, `W10-T12`, `BSD-3-Clause` — standalone `pytorch/kineto` was archived `2026-09-28` and upstreamed into `pytorch/pytorch`)** + **`HTA v0.6.1`** (`W10-T13`, `MIT`), `Nsight Systems` (`nsys`), or `ROCm/rocm-systems` (`therock-10.2`, `rocprofv3`) before running `ncu`. Fix exposed CPU/dataloader idle (`spawn`/`forkserver` instead of `fork` CoW blowups; `gc.disable()` + barrier-synchronized `gc.collect()` across ranks to stop rank stragglers; `pin_memory=True`; `torch.compile`/CUDA Graphs) and exposed `NCCL` communication (`FSDP2` / `DeepSpeed v0.20.2` `W10-T14` / `Megatron-LM core_v0.20.1` `W10-T15`) before micro-optimizing kernels in `OpenAI Triton v3.9.0` (`W10-T10`) or `NVIDIA CUTLASS v4.9.0` (`W10-T11`, minding `python/CuTeDSL` EULA) + `FlashAttention-3`. Always synchronize asynchronous device dispatch before reading host timers: **`torch.cuda.Event` + `torch.cuda.synchronize()`** in PyTorch, **`jax.block_until_ready()`** in JAX, and L2 cache flushing via `triton.testing.do_bench` (`W10-A05`). Retest final end-to-end changes with tracing disabled.
- **Remote Model API Observability Wall:** A client account calling a managed/remote model endpoint can measure client clocks, token usage, and HTTP/stream errors, while GPU utilization, batch size, KV-cache pressure, and device energy remain unobserved—record unobserved device metrics explicitly as unavailable rather than `0`.

---

## 2. RAG, Embeddings & Vector Database Benchmarking (`W10-M11`–`W10-M13`, `W10-A06`, `W10-A07`)

### 4-Axis Pareto, Index Tradeoffs & Filtered-ANN Selectivity Cliffs

- **Recall-Matched Pareto Rule (`W10-M11`, `W10-A06`):** Trading `0.05` of `Recall@10` on `HNSW` shifts `QPS` by `3×–10×`. Never compare raw `QPS` across engines at mismatched recall: plot full **`(Recall@k, QPS, p99, $/QPS)`** Pareto curves against exact ground truth (`Faiss IndexFlat` `W10-T20`, `MIT`, `v1.16.1`), pinning `Recall@10 >= 0.95` and `>= 0.99`, and report RAM-to-index ratio, index build time, and update rate.
- **`HNSW` vs `IVF-PQ` vs `DiskANN` (`W10-P12`, `W10-P13`):** In-memory `HNSW` delivers top QPS at `1.5×–2.5×` raw vector RAM; `IVF-PQ` compresses RAM `8×–32×` with lower recall ceilings unless rescored; **`DiskANN`** (`Vamana` graph on NVMe + PQ in RAM) serves billion-scale corpora at `< 5 ms` with `~10×` less RAM. **Cold-Cache NVMe Protocol (`V2 W10-Q2`):** For `DiskANN` and `mmap` engines (`Qdrant`/`LanceDB`), evict OS page cache explicitly with **`vmtouch -e`** (or `drop_caches`) on `SNIA PTS` steady-state local NVMe with `io_uring` to avoid warm-RAM illusions.
- **Filtered-ANN Post-Filter Starvation vs Pre-Filter Cliff (`W10-M12`, `W10-A07`):** Always sweep metadata predicate selectivity logarithmically across **`p ∈ {100%, 50%, 10%, 1%, 0.1%}`** (uncorrelated and correlated attributes). Unfiltered **post-filtering** starves `ef_search` candidates and returns `< k` or `0` rows when $p \le 5\%$; naive **pre-filtering** brute-force scans collapse `p99` by `10×–100×` in the `1%–20%` mid-selectivity valley. Remedy via filter-aware graph edges (`Filtered-DiskANN`, `ACORN`, `Qdrant` payload-indexed HNSW), per-tenant sub-indexes (`Weaviate`), or **`pgvector` `0.8+`/`v1.0.0` iterative scans (`SET hnsw.iterative_scan = 'relaxed_order'`)** bounded by `hnsw.max_scan_tuples`.
- **E2E RAG Stage Decomposition (`W10-M13`):** Instrument every stage with OTel spans ($T_{\text{guard,in}} + T_{\text{rewrite}} + T_{\text{embed}} + \max(T_{\text{vec+filter}}, T_{\text{bm25}}) + T_{\text{fuse}} + T_{\text{rerank}} + T_{\text{prompt}} + T_{\text{LLM,TTFT}}$), attributing overlapping async stages along the actual critical path rather than naively summing concurrent spans, so teams do not shave `8 ms` off vector lookup while unbatched cross-encoder reranking burns `180 ms` (use Rust **`text-embeddings-inference v1.10.1` (`2026-12-02`)**, `W10-T19`, `Apache-2.0`, for sequence-sorted zero-padding embedding/reranking). Isolate retrieval on a fixed corpus/truth set separately from generation quality using `BEIR`, `MTEB`, and audited `RAGAS` (`context_recall` / `faithfulness`, `W10-P15`).

### Vector Database & Benchmark Suite Selection (`W10-T16`–`W10-T26`)

| Engine / Harness (Card) | Verified Release | Exact SPDX License & Commercial Flag | Primary Index / Filtered-ANN Strategy | Best-Fit RAG Scale & Pareto Niche |
| :--- | :--- | :--- | :--- | :--- |
| **`Qdrant`** (`W10-T21`) | `v1.20.3` (`2026-12-01`) | `Apache-2.0` (`FREEMIUM-SAAS` Cloud) | Rust `HNSW` + SQ/BQ/PQ + `mmap`; payload-indexed filterable graph edges | Single-digit `ms` `p99` filtered dense+sparse hybrid search on tight RAM. |
| **`Milvus`** (`W10-T22`) | `v3.0.7` (`2026-11-30`) | `Apache-2.0` (`FREEMIUM-SAAS` Zilliz) | `HNSW`, `IVF-PQ`, `DiskANN`, `GPU_CAGRA`; bitset + partition-key pruning | `10M–1B+` disaggregated storage/compute or GPU-accelerated ANN clusters. |
| **`Weaviate`** (`W10-T23`) | `v1.41.2` (`2026-12-08`) | **`BSD-3-Clause` outside `wl/` + proprietary Weaviate License inside `wl/`** (`OPEN-CORE-PAID-FEATURES`) | `HNSW`, flat, PQ/BQ/RQ; native per-tenant isolated sub-indexes | High-tenant SaaS isolating per-tenant indexes cleanly (mind `wl/` enterprise key). |
| **`pgvector`** (`W10-T24`) | `v1.0.0` (`2026-12-08`) | `PostgreSQL` (`0-EUR-OSS`) | ACID `HNSW`, `IVFFlat` (`halfvec`/`bit`); **`hnsw.iterative_scan = 'relaxed_order'`** | `<= 10M–50M` vectors requiring ACID SQL joins/RLS with zero dual-write drift. |
| **`LanceDB`** (`W10-T25`) | `v0.42.1` (`2026-11-30`) | `Apache-2.0` (`FREEMIUM-SAAS` Cloud) | Disk/S3-native `IVF-PQ`/`IVF-HNSW-SQ` on Arrow/Lance; predicate pushdown | Embedded/serverless object-store RAG prioritizing `$/QPS` over sub-2ms RAM latency. |
| **`Vespa`** (`W10-T26`) | `v8.804.15` (`2026-12-09`) | `Apache-2.0` (`FREEMIUM-SAAS` Cloud) | Mutable `HNSW` + `BM25` + `ColBERT` + in-node ONNX cross-encoder reranking | Multi-stage hybrid retrieval + zero-hop phased ranking at high QPS. |
| **`Faiss`** (`W10-T20`) | `v1.16.1` (`2026-12-04`) | `MIT` (`0-EUR-OSS`) | `Flat`, `IVF-PQ`, `HNSW`, `RaBitQ`; bitset `IDSelector` | Exact `Recall@k` ground truth + embedded C++/CUDA ANN library. |
| **`ANN-Benchmarks`** (`W10-T16`) / **`VectorDBBench`** (`W10-T17`) / **`Big-ANN`** (`W10-T18`) | Rolling / `v2.0.0` (`2026-09-10`) / `v0.3.0` (active `2026-10-30`) | `MIT` (`0-EUR-OSS`; note `VectorDBBench` maintained by Zilliz — verify parity independently) | 1M in-RAM libs / client-server DBs (`QPS`, `p99`, `$/QPS`) / `10^9` filtered+streaming | Standard Pareto harnesses across algorithm, DB, and billion-scale NVMe tiers. |

---

## 3. Multimodal (`VLM`), Diffusion & Real-Time Speech (`V2 §6.5`, `D42`)

- **Real-Time Factor Disambiguation (`RTF` vs `RTFx`, `D42`):** For ASR/TTS/audio-video pipelines, define $\text{RTF} = T_{\text{proc}} / T_{\text{media}}$ (**`< 1.0` = faster than real time**; `> 1.0` guarantees streaming underrun). Because several benchmarks report the inverse **`RTFx = 1 / RTF`** (**`> 1.0` = faster**), always print the formula alongside every number.
- **Time to First Audio (`TTFA`):** Measure end-to-end conversational voice latency from end-of-user-speech through VAD endpointing + ASR finalization + LLM `TTFT` + TTS first audible non-silent acoustic sample (stripping container/padding silence). Interactive voice agents target **`TTFA <= 200–300 ms`** (`voice-to-voice <= 500 ms`).
- **VLM Tiled Visual-Token Prefill Cliff:** High-resolution dynamic-patching vision encoders (ViT/SigLIP) expand a single image into **`500–4,000+` visual tokens**, driving `TTFT` sharply into compute-bound prefill and multiplying KV-cache VRAM (`W10-F01`). Benchmark VLMs over explicit `{resolution_tier, image_count, text_tokens}` grids rather than text-only prompts.
- **Diffusion Serving:** Track Time-to-First-Frame (`TTFF`), per-step UNet/DiT latency, VAE decode time, and `(FID/CLIP Quality NI, Steps/CFG, Latency, $/image)` Pareto frontiers across distilled vs full-step schedules.

---

## 4. Agentic Runtime Performance & OTel GenAI Observability (`W10-M14`, `W10-M15`, `W10-A08`, `W10-F04`)

### Multi-Turn $O(T^2)$ Token Inflation & Prompt-Cache Hygiene (`W10-F04`)

Across an agent trajectory of $T$ turns with initial prefix $P_0$ (system prompt + tool schemas) and per-turn append $\Delta$:

$$C_{\text{in}}(T) = \sum_{t=1}^{T}\bigl(P_0 + (t-1)\Delta\bigr) = T P_0 + \frac{T(T-1)}{2}\Delta = \Theta(T^2 \Delta)$$

**Worked Verification (`W10-F04`):** With tool-allowlisted $P_0 = 25{,}000$ tokens (vs `87,000` un-allowlisted MCP schemas measured in Goodfetch), $\Delta = 2{,}000$ tokens/turn, and $T = 40$ turns:
- Cumulative input reaches **`2,560,000` tokens** — **`24.85×`** the `103,000` unique fresh tokens (`95.98%` ideal prompt-cache hit rate).
- With `90%` cache-read discount ($\rho_r = 0.10$), billable equivalent tokens drop to **`374,450`** (**`85.37%`** savings at $\rho_w = 1.25$ write surcharge) or **`348,700`** (**`86.38%`** savings at $\rho_w = 1.00$ auto prefix cache).
- **Prefix-Busting Penalty:** A **single mid-session prefix mutation at turn `21`** (e.g., shifting timestamp or reordered MCP tool list invalidating `63,000` tokens) adds `72,450` billable tokens — a **`+19.35%` session cost penalty**. Keep prefixes strictly append-only and guard cache TTLs across slow tool runs.

### Tool Fan-Out, Semantic Caching, Guardrails & Efficiency Tuple

- **Parallel vs Serial Tool Fan-Out (`W10-M15`):** Executing $m$ independent tool calls in parallel yields speedup $S_{\text{fanout}} = \sum_{i=1}^m t(u_i) / (\max_i t(u_i) + t_{\text{orch}})$ while preventing extra LLM turns from multiplying $O(T^2)$ context cost.
- **Semantic Cache & Guardrail Overhead (`W10-M15`):** Always pair semantic cache net gain $h_{\text{sem}}(T_{\text{LLM}} - T_{\text{lookup}}) - (1 - h_{\text{sem}}) T_{\text{lookup}}$ with **semantic false-hit rate** (stale or cross-tenant answers). Run output safety guardrails asynchronously per streaming window — synchronous full-response output classifiers collapse streaming `TTFT` into full `E2EL`.
- **OTel GenAI Semantic Conventions & 4-Metric Serving Efficiency Tuple (`V2 W10-Q6`):** Correlate multi-step RAG/Agent spans via OpenTelemetry GenAI Semantic Conventions + Prometheus Native Histogram Exemplars and track: (1) **Verified SLO Goodput** (`req/s` & `tok/s` meeting quality + `TTFT` + `ITL`), (2) **`$/1M SLO-compliant tokens`** (recording price time range and currency), (3) **`J/1k verified tokens`** (via `NVML` cumulative energy counters over windows `>= 10 s` / `Zeus`, never instantaneous power samples), and (4) **`gCO2eq / 1M verified tokens`** (`SCI` including GPU embodied carbon; see [Memory, OS & Energy](../04-memory-caches-os-io-network-energy.md)). For the 23 agentic code-optimization benchmarks and METR `25%` reward-hacking defenses, see [Industrial Case Studies & Agentic Perf](../10-industrial-case-studies-and-agentic-perf.md).

---

## 5. AI, LLM & On-Device ML Tooling Support Matrix (`V3-CD06` & `V3-CD11` Reconciled)

*All GPU datacenter engines and training stacks below enforce `V3-CD06` virtualization/passthrough `PARTIAL(...)` qualifiers, `X3-12` (`NVIDIA CUTLASS` `python/CuTeDSL` EULA), `X1-D18` (`Triton` no upstream Windows), and `W10-T09` Mobile MLPerf scoping.*

| Tool (Canonical ID) | Verified Release & Date | Exact SPDX / Cost Flag | Linux Bare-Metal | Linux Cloud / KVM VM | Containers / K8s | macOS (Apple Silicon) | Windows | Mobile (iOS / Android) | Browser |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`vLLM`** (`W10-T01`) | `v0.35.0` (`2026-12-08`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `PARTIAL(requires physical GPU passthrough / NVIDIA or ROCm Container Toolkit)` | `PARTIAL(requires physical GPU passthrough / NVIDIA or ROCm Container Toolkit)` | `PARTIAL(CPU/Metal experimental; Linux CUDA/ROCm primary)` | `PARTIAL(WSL2 Linux container recommended)` | `UNSUPPORTED(server GPU serving engine)` | `UNSUPPORTED(server engine)` |
| **`SGLang`** (`W10-T02`) | `v1.0.0` (`2026-12-04`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `PARTIAL(requires physical GPU passthrough / NVIDIA or ROCm Container Toolkit)` | `PARTIAL(requires physical GPU passthrough / NVIDIA or ROCm Container Toolkit)` | `PARTIAL(CPU/MPS dev only; Linux CUDA/ROCm primary)` | `PARTIAL(via WSL2 Linux containers)` | `UNSUPPORTED(datacenter GPU engine)` | `UNSUPPORTED(datacenter engine)` |
| **`TensorRT-LLM`** (`W10-T03`) | `v1.3.0` (`2026-11-20`) | **`Apache-2.0` EXCEPT `7` proprietary kernel/cubin dirs** (`NON-OSI-COMMERCIAL`) | `FULL` | `PARTIAL(requires physical GPU passthrough / NVIDIA Container Toolkit)` | `PARTIAL(requires physical GPU passthrough / NVIDIA Container Toolkit)` | `UNSUPPORTED(requires NVIDIA CUDA GPUs)` | `PARTIAL(select builds; multi-GPU/FP8 targets Linux)` | `UNSUPPORTED(requires NVIDIA CUDA GPUs)` | `UNSUPPORTED(requires NVIDIA CUDA GPUs)` |
| **`llama.cpp` / `llama-bench`** (`W10-T04`) | `v1.1.1` (`2026-12-04`) | `MIT` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(Wasm/WebGPU ports e.g. wllama)` |
| **`MLX-LM`** (`W10-T05`) | `v0.32.2` (`2026-10-16`) | `MIT` (`0-EUR-OSS`) | `PARTIAL(Linux CPU/CUDA backend exists; Apple Silicon primary)` | `UNSUPPORTED(macOS Apple Silicon primary)` | `UNSUPPORTED(macOS Apple Silicon primary)` | `FULL` | `UNSUPPORTED(no Apple Metal backend)` | `PARTIAL(MLX Swift on iOS; Python mlx-lm macOS)` | `UNSUPPORTED(native Metal/Python)` |
| **`NVIDIA Dynamo`** (`W10-T06`) | `v1.7.1` (`2026-12-04`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `PARTIAL(requires physical GPU passthrough & RDMA/NVLink for NIXL)` | `PARTIAL(requires physical GPU passthrough / NVIDIA Container Toolkit)` | `UNSUPPORTED(Linux datacenter GPU/RDMA)` | `UNSUPPORTED(Linux datacenter GPU/RDMA)` | `UNSUPPORTED(datacenter orchestrator)` | `UNSUPPORTED(datacenter orchestrator)` |
| **`GuideLLM`** (`W10-T07`) | `v0.9.0` (`2026-12-08`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(Python CLI; Linux best for high-RPS sockets)` | `HOST-ONLY(external HTTP client)` | `HOST-ONLY(external HTTP client)` |
| **`NVIDIA AIPerf`** (`W10-T08`) | `v0.14.0` (`2026-11-20`, **supersedes deprecated `genai-perf`**) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `PARTIAL(client runs; DCGM telemetry Linux NVIDIA)` | `PARTIAL(via WSL2/Docker)` | `HOST-ONLY(external client harness)` | `HOST-ONLY(external client harness)` |
| **`MLPerf Inference / LoadGen`** (`W10-T09`, alias `W3-T15`) | GitHub **`v5.1.1` (`2025-10-28`)** + PyPI **`mlcommons-loadgen 6.0.17` (`2026-07-24`)** | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `PARTIAL(LoadGen C++ builds; datacenter suite Linux)` | `PARTIAL(LoadGen builds; reference scripts Linux)` | `PARTIAL(LoadGen C++ embeds via separate MLPerf Mobile app; datacenter reference suite is Linux)` | `UNSUPPORTED(native C++/Python LoadGen)` |
| **`text-embeddings-inference`** (`W10-T19`) | `v1.10.1` (`2026-12-02`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `PARTIAL(CPU FULL; GPU FlashAttention requires GPU passthrough)` | `PARTIAL(CPU FULL; GPU requires Container Toolkit)` | `PARTIAL(CPU/Metal Candle builds)` | `PARTIAL(Docker/WSL2 primary)` | `UNSUPPORTED(server Rust/GPU service)` | `UNSUPPORTED(server service)` |
| **`PyTorch Profiler`** (`W10-T12`, upstreamed archived `pytorch/kineto` `2026-09-28`) | `v2.15.0` (`2026-10-28`) | `BSD-3-Clause` (`0-EUR-OSS`) | `FULL` | `PARTIAL(CPU trace FULL; CUPTI GPU trace requires GPU passthrough)` | `PARTIAL(CPU trace FULL; CUPTI requires GPU Container Toolkit)` | `PARTIAL(CPU/MPS trace; no CUPTI CUDA)` | `PARTIAL(local CPU/CUPTI GPU trace only; FSDP2/NCCL distributed collectives are Linux-only)` | `PARTIAL(ExecuTorch/PyTorch Mobile trace tooling)` | `UNSUPPORTED(native C++/Python runtime)` |
| **`OpenAI Triton`** (`W10-T10`) | `v3.9.0` (`2026-10-27`) | `MIT` (`0-EUR-OSS`) | `FULL` | `PARTIAL(requires physical GPU passthrough / NVIDIA or ROCm Container Toolkit)` | `PARTIAL(requires physical GPU passthrough / NVIDIA or ROCm Container Toolkit)` | `UNSUPPORTED(CUDA/ROCm/XPU only; no Apple Metal)` | `UNSUPPORTED(no upstream Windows support in README; community forks only)` | `UNSUPPORTED(datacenter GPU compiler)` | `UNSUPPORTED(datacenter GPU compiler)` |
| **`NVIDIA CUTLASS`** (`W10-T11`) | `v4.9.0` (`2026-12-02`) | **`MIXED-LICENSE`**: `BSD-3-Clause` C++ core; **`python/CuTeDSL` under proprietary NVIDIA EULA**; `skills/cute-dsl-deprecation-migration` `CC-BY-4.0 AND Apache-2.0` | `FULL` | `PARTIAL(requires physical GPU passthrough / NVIDIA Container Toolkit)` | `PARTIAL(requires physical GPU passthrough / NVIDIA Container Toolkit)` | `UNSUPPORTED(NVIDIA CUDA architecture only)` | `FULL` | `UNSUPPORTED(NVIDIA CUDA architecture only)` | `UNSUPPORTED(NVIDIA CUDA architecture only)` |
| **`DeepSpeed`** (`W10-T14`) | `v0.20.2` (`2026-11-28`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `PARTIAL(requires physical GPU passthrough / NVIDIA or ROCm Container Toolkit)` | `PARTIAL(requires physical GPU passthrough / NVIDIA or ROCm Container Toolkit)` | `UNSUPPORTED(Linux CUDA/ROCm/XPU/HPU clusters)` | `PARTIAL(experimental single-node Windows; distributed Linux-only)` | `UNSUPPORTED(datacenter distributed training)` | `UNSUPPORTED(datacenter distributed training)` |
| **`ExecuTorch`** (`V2 §6.6`, `V3-MR09`) | `v1.6.0` (`2026-11-12`) | `BSD-3-Clause` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(host export/CPU; mobile NPU targets primary)` | `FULL` | `UNSUPPORTED(native/embedded AOT runtime)` |
| **`LiteRT`** (`V2 §6.6`, `V3-MR09`) | `v2.4.1` (`2026-11-28`) | `Apache-2.0` (`0-EUR-OSS`) | `FULL` | `FULL` | `FULL` | `FULL` | `PARTIAL(desktop CPU; Android/iOS NPU delegates primary)` | `FULL` | `PARTIAL(LiteRT Web Wasm/WebGPU)` |
| **`ONNX Runtime`** (`V2 §6.6`, `V3-MR09`) | `v1.32.0` (`2026-11-13`) | `MIT` (`0-EUR-OSS`) | `FULL` | `PARTIAL(CPU EP FULL; GPU EPs require GPU passthrough)` | `PARTIAL(CPU EP FULL; GPU EPs require Container Toolkit)` | `FULL` | `FULL` | `FULL` | `PARTIAL(ONNX Runtime Web Wasm/WebGPU)` |

### Retired / Deprecated AI Profiling & Benchmarking Tools (Do NOT Adopt as New)

| Tool / Repo | Status | Replacement |
| :--- | :--- | :--- |
| **`pytorch/kineto`** (standalone repo) | **`Archived (2026-09-28)`** | Upstreamed directly into `pytorch/pytorch` (`v2.15.0`, `W10-T12`). |
| **`ROCm/rocprofiler-sdk` & `ROCm/rocprofiler`** | **`Archived (last release rocm-7.2.4)`**; `ROCm/rocprofiler-compute` `develop_deprecated` (`archived=false`) | Active development consolidated into **`ROCm/rocm-systems`** (`therock-10.2`, `2026-11-18`). |
| **`genai-perf`** (`triton-inference-server/client`) | **Deprecated** | Superseded by **`NVIDIA AIPerf`** (`ai-dynamo/aiperf v0.14.0`, `Apache-2.0`, `W10-T08`). |
| **`grafana/pyroscope-skills`** | **`Archived (2026-08-26)`** | Do not install; use active `0-EUR-OSS` skills listed in [Industrial Case Studies & Agentic Perf](../10-industrial-case-studies-and-agentic-perf.md). |

---

## Cross-Links

- [← Wiki Index](../index.md) · [Measurable Dimensions Matrix](../01-measurable-dimensions-matrix.md) · [OSS Tools Catalog](../09-oss-tools-catalog.md)
- **Silicon, OS & Stats Layers:** [GPU, NPU, Graphics & AI Silicon](../03-gpu-npu-graphics-ai.md) · [Memory, OS, I/O, Network & Energy](../04-memory-caches-os-io-network-energy.md) · [Scientific Methodology & Statistics](../05-scientific-methodology-and-statistics.md)
- **Sibling Frameworks:** [Databases, Storage & Data (`pgvector`, Hybrid Search)](./databases-storage-data.md) · [Mobile, Desktop & Games (On-Device ML)](./mobile-desktop-games.md)
- **Blueprints & Agentic Perf:** [Python, AI & GPU Blueprint (`BP-07`)](../08-e2e-app-blueprints/python-ai-gpu.md) · [Industrial Case Studies & Agentic Perf](../10-industrial-case-studies-and-agentic-perf.md) · [Verification Ledger](../12-verification-ledger-and-cross-model-protocol.md)
