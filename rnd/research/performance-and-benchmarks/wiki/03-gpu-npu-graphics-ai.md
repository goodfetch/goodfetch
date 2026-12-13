# 03 — GPU, NPU, TPU Silicon, Real-Time Graphics, ML Training & On-Device Edge AI

[← Wiki Index](./index.md) | [Previous: 02 Silicon, Binary & Formal](./02-silicon-binary-compiler-formal.md) | [Next: 04 Memory, Caches, OS, I/O, Network & Energy](./04-memory-caches-os-io-network-energy.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

> **Quick Navigation & Key Takeaways**
> - **Timeline Before Counters:** Always capture a system timeline (`nsys`, `rocprofv3`, `Metal System Trace`, `XProf`, `PyTorch Profiler`+`HTA`) to isolate CPU/dataloader/copy/NCCL idle bubbles *before* launching `ncu` kernel counter replay; verify final wins on unprofiled end-to-end runs with synchronized device clocks.
> - **Dense Peaks & Empirical Bandwidth:** Never divide dense models by `2:4` sparsity peaks (`H100`/`H200` dense FP16 = `989.0 TFLOP/s`; **`B200` dense BF16 = `2,250.0 TFLOP/s`**, peak ridge `281.25 FLOP/B`); distinguish theoretical datasheet peak HBM bandwidth (`3.35`/`4.80`/`8.00 TB/s`) from measured sustained bandwidth, and account for PagedAttention KV block slack (`W2-F05`).
> - **2026 Accelerator Ecosystem & Licenses:** `AMD ROCm` active development is in **`ROCm/rocm-systems` `therock-10.2`** (`rocprofiler`/`rocprofiler-sdk` archived at `rocm-7.2.4`; `rocprofiler-compute` `develop_deprecated`; `SQ_LDS_BANK_CONFLICT` = stalled cycles); **`Intel GPA 2025.1` is EOL** (discontinued 2026); **`CUTLASS v4.9.0`** `python/CuTeDSL` carries a proprietary NVIDIA EULA; **`AMD RGP v2.7.1`** is multi-component (`MIT` + Qt `LGPL-3.0` + `RGA` `amdvlk64` `EULA.txt`); **`pytorch/kineto`** is archived into `pytorch/pytorch v2.15.0`; **`OpenXLA XProf`** spans GitHub `xprof-v2.23.2` and PyPI `2.24.3`.
> - **Graphics & Edge Walls:** Apple Metal TBDR supports `.atStageBoundary` only (never `.atDrawBoundary`); handle Vulkan `timestampValidBits` wraparound and clipped union busy fractions; contrast PresentMon `1%`/`0.1%` Low FPS vs nearest-rank `p99`; verify Core ML / NPU actual execution (`preferred ≠ executed cycles`) and `KernelBench` `fast_p` empty-set bounds.
> - **Sections:** [1. GPU, NPU & TPU Silicon Metrology](#1-gpu-npu--tpu-silicon-architecture--metrology) · [2. Dense Roofline & KV-Cache Block Slack](#2-gpu-dense-roofline-hierarchical-roofline--kv-cache-block-slack) · [3. Real-Time Graphics & WebGPU](#3-real-time-graphics-frame-pacing--webgpu-metrology-w1-m15-w1-a09-w2-f01-w2-f02-w2-f09) · [4. Distributed ML Training](#4-distributed-ml-training-performance-metrology-w10-m09-w10-m10-w10-t10t15-w10-f03) · [5. On-Device Edge ML](#5-on-device--edge-ml-inference-profiling) · [6. Reconciled Support Matrix](#6-reconciled-accelerator--training-support-matrix)

---

> **Scope & Architectural Layers:** `L1-Silicon/HW` and `L5-Framework/Engine` accelerator metrology spanning NVIDIA Hopper/Blackwell, AMD Instinct CDNA 3/RDNA, Apple Metal `AGX` TBDR/UMA, Intel Xe, Google TPU, AWS Trainium, Mobile NPUs, WebGPU/native graphics timestamping, distributed ML training (`MFU`/`HFU`, `NCCL` overlap, `PyTorch Profiler`+`HTA`), and on-device edge ML runtimes (`ExecuTorch`, `LiteRT`, `ONNX Runtime`). Primary canonical cards: `W1-M08`–`W1-M15`, `W1-T05`–`W1-T13`, `W1-P03`–`W1-P05`, `W1-A07`–`W1-A10`, `W1-F02`, `W1-F04`, `W2-F01`–`F05`, `W2-F09`, `W2-F11`, `W10-M09`–`W10-M10`, `W10-T10`–`W10-T15`, `W10-P10`–`W10-P11`, `W10-A04`–`W10-A05`, `W10-F03`. *(For LLM inference serving `TTFT`/`TPOT`/`ITL`, Llama-3.1-70B KV-cache sizing `W10-F01`, RAG, and Vector DBs, see [07-frameworks/ai-llm-serving.md](./07-frameworks/ai-llm-serving.md).)*

---

## 1. GPU, NPU & TPU Silicon Architecture & Metrology

Accelerator performance breaks into four orthogonal axes: **arithmetic throughput** (`Compute SOL%` / `MXU` utilization), **memory hierarchy & interconnect bandwidth** (`L1`/Shared/LDS, `L2`, `HBM3`/`HBM3e`, `UMA`, `PCIe`, `NVLink`), **latency hiding & divergence** (occupancy, register granularity, warp/wavefront stalls), and **host-to-device scheduling/offload** (launch overhead, DMA copies, silent CPU fallback). Always start and stop device intervals on a named queue/clock: a host launch returns while the device is still executing, and a synchronization fence covers only its dependencies while potentially including host wakeup latency.

### 1.1 Accelerator Silicon & Vendor Profiler Landscape

| Silicon Family | Execution & Memory Geometry | Canonical Timeline & Deep-Kernel Profilers | Mandatory Hardware, License & Privilege Traps |
| :--- | :--- | :--- | :--- |
| **NVIDIA Hopper (`sm_90`) & Blackwell (`sm_100`)** | `32`-thread warps, `4` SMSPs/SM, Tensor Cores, `TMA`, HBM3 (`3.35 TB/s` peak H100 SXM5) / HBM3e (`4.80 TB/s` peak H200 SXM; `8.00 TB/s` peak B200), `NVLink 4` (`900 GB/s`) / `NVLink 5` (`1.8 TB/s` bidir/GPU, `14.4 TB/s` 8-GPU HGX) (`W1-M12`) | **`Nsight Systems 2026.6.1`** (`nsys`, `CUDA 13.5`, `NIXL`), **`Nsight Compute 2026.4.1`** (`ncu`), **`CUPTI`** (`W1-T05`, `NON-OSI-COMMERCIAL`), **`NVIDIA DCGM`** (git tag **`v4.7.0`** `2026-10-21`, no GitHub release object) & **`NVTX v3.7.0`** (`W1-T06`, `Apache-2.0` / `Apache-2.0 WITH LLVM-exception`, `OPEN-CORE-PAID-FEATURES`) | **`MPS` corrupts `ncu` kernel replay** and warp stall counters — disable `MPS` or isolate in hardware **`MIG`** (`W1-A07`). **`CUPTI` PC sampling overhead is mode-dependent** (`~2%–50%+` continuous on Volta+, up to `2×–20×` kernel-serialized per NVIDIA docs — reject fixed `< 5%` myths, `W1-M10`). `DCGM` in K8s requires a **privileged host DaemonSet / NVIDIA GPU Operator**. |
| **AMD Instinct (`CDNA 3` `MI300X`) & `RDNA`** | `MI300X`: `304` CUs, **`Wave64`**, `MFMA` Matrix Cores, `5.3 TB/s` peak HBM3; `RDNA`: **`Wave32`** (`W1-M10`, `W1-M12`) | **`ROCm/rocm-systems`** **`therock-10.2`** (`2026-11-18`, ROCm 10.x, **`MIT`**) hosting active `projects/rocprofiler-sdk` (**`rocprofv3`**) & `projects/rocprofiler-compute` (**`rocprof-compute`**, `W1-T07`); **`AMD Radeon GPU Profiler (RGP) v2.7.1`** (`2026-10-06`, `W1-T08`, SQTT Wave32 timelines) | **Repo Status:** Standalone `ROCm/rocprofiler` & `ROCm/rocprofiler-sdk` are **archived** (`amd-staging_deprecated`, final standalone `rocm-7.2.4` `2026-05-29`); `ROCm/rocprofiler-compute` has `archived=false` with **`default_branch: develop_deprecated`** (use `ROCm/rocm-systems`). **`rocprofv3` beta kernel replay** warns of external-state side effects on stateful kernels. **`SQ_LDS_BANK_CONFLICT`** counts **stalled cycles** (NOT NVIDIA conflict cardinality). **`RGP v2.7.1` license:** root `LICENSE.txt` is **AMD `MIT`**, `RGP_NOTICES.txt` includes `Qt 6.7.0 LGPL-3.0`, **`EULA.txt` governs specifically the bundled `amdvlk64` Vulkan driver in RGA** (binary source unpublished); Linux Mesa **`RADV`** capture differs from AMD Developer Panel. |
| **Apple Silicon `AGX` (`M1`–`M4`)** | Tile-Based Deferred Renderer (**`TBDR`**), `32`-thread `SIMDgroup`, `32 KiB` threadgroup tile memory, Unified Memory Architecture (**`UMA`**) (`W1-M13`) | **`Apple Instruments`** (`Metal System Trace`, `Core ML`, `kpc`/`xctrace`) & **`Xcode GPU Frame Capture`** (`W1-T12`, `NON-OSI-COMMERCIAL`), Metal 4 `MTL4CounterHeap` | **Per-draw timestamp wall:** Apple Silicon TBDR GPUs return **`false` for `device.supportsCounterSampling(.atDrawBoundary)`** and support **`.atStageBoundary` only** (no mid-pass per-draw GPU timestamps). Excess geometry overflowing the on-chip parameter buffer triggers **partial renders** (tile flush to DRAM + reload). `MTLStorageModeShared` removes PCIe copies, yet CPU & GPU contend on the same LPDDR5/5X fabric (`W1-M12`). **Core ML Compute Plan** reports compiler *preferred* placement — preferred ≠ executed hardware cycles; confirm with on-device timing. |
| **Intel Xe (Arc / Data Center) & AI Boost NPU** | `Level Zero` compute runtime + `OpenVINO` NPU graph offload | **`Intel VTune Profiler 2026.7.0`** (`2026-11-18`, GPU + OpenVINO NPU + Int8/FP8 counts, `W1-T11`, `NON-OSI-COMMERCIAL`); graphics via **`Microsoft PIX`** / **`RenderDoc v1.47`** | **`Intel GPA` End-of-Life Warning:** **`Intel GPA 2025.1`** is the final release — Intel discontinued support and downloads in **`2026`**. Do NOT recommend `Intel GPA`; use **`VTune`** for GPU/NPU compute and **`PIX`/`RenderDoc`** for DX12/Vulkan graphics. SEP driver requires bare-metal or passthrough. |
| **Google TPU (`v5p` / `v6e` Trillium)** | Systolic-array **`MXU`** (`128×128` v5p, `2.76 TB/s` HBM; `256×256` v6e Trillium, `1.64 TB/s` HBM) + ICI / Optical Circuit Switching (`W1-P05`, Jouppi ISCA 2017 `10.1145/3079856.3080246` / ISCA 2023 `10.1145/3579371.3589350`) | **`OpenXLA XProf`** (`W1-T10`, `openxla/xprof`, **`Apache-2.0`**): GitHub release **`xprof-v2.23.2` (`2026-09-16`)** / PyPI wheel **`2.24.3` (`2026-11-25`)** — HLO op attribution, `MXU` utilization, HBM/ICI roofline, input-pipeline breakdown | Matrix dimensions not multiples of **`128`** (v5p) or **`256`** (v6e) pad systolic lanes with zeros, inflating apparent FLOPs while collapsing useful `MFU` (`W1-M14`, `W1-A10`). Local Linux bare-metal runs CPU/GPU CUPTI collection only; hardware TPU telemetry requires Cloud TPU VMs or device plugin passthrough. |
| **AWS Trainium2, Apple `ANE` & Qualcomm Hexagon `HTP`** | Trainium2: `NeuronCore-v3` (`96 GiB` HBM, `2.9 TB/s`); `ANE` & Hexagon `HTP`: graph-compiled mobile/edge NPUs | **`AWS neuron-profile`/`neuron-monitor`** & **`Qualcomm QNN`** (`qnn-profile-viewer`, `libQnnHtp.so`, `W1-T13`, `NON-OSI-COMMERCIAL`); `Core ML` Instruments (`W1-T12`) | **Silent CPU Fallback Audit (`W1-A10`):** A single unsupported op, dynamic shape, or misaligned `dtype` partitions graphs off NPU onto CPU, injecting DMA copy + sync barriers. CPU `perf`/`kpc` are completely blind inside ANE/HTP/TPU engines — gate CI on `CPU Fallback Ratio == 0%` (or explicit allowlisted boundary ops). |

### 1.2 GPU Occupancy Cliffs, Warp Stalls, Coalescing, Bank Conflicts & Wavefront Disambiguation (`W1-M09`–`W1-M11`, `W1-A08`, `W1-F04`)

- **Critical Naming Disambiguation — NVIDIA `L1TEX` Memory "Wavefront" ≠ AMD Execution Wavefront:** In NVIDIA Nsight Compute (`ncu`), an **`L1TEX` "wavefront"** is a memory-pipe work package emitted to service sector requests from a warp (excess memory wavefronts indicate uncoalesced accesses or shared-memory bank conflicts). On AMD GPUs (`CDNA`/`RDNA`), a **wavefront (`Wave64` / `Wave32`)** is the SIMT execution group analogous to an NVIDIA 32-thread warp (`Wave64` on `CDNA 3` suffers steeper branch-divergence penalties than `Wave32` on irregular control flow). Never conflate the two counters across vendors.
- **Warp / Wavefront Stall Breakdown (`W1-M10`):** High `not_selected` stalls are **healthy** (ready warps waiting for issue slots, proving latency is hidden), whereas high `long_scoreboard` stalls signal unhidden HBM/L2 latency. Branch divergence inside a warp/wavefront serializes masked paths, halving useful throughput even at high issue rate. Note also that GPU board utilization (`nvidia-smi` busy fraction), SM warp occupancy (resident warps ÷ ceiling warps), and Tensor Core active cycles have **distinct denominators** and are not interchangeable.
- **Global Memory Coalescing & Shared/LDS Bank Conflicts (`W1-M11`):**
  - Coalescing efficiency $\eta_{\text{coal}} = \text{Requested Bytes} / \text{Transferred Sector Bytes}$ (`32 B` sectors / `128 B` cache lines on NVIDIA): strided AoS loads trigger up to `32` sectors per warp (`3.125%` efficiency for 4-byte elements).
  - Power-of-two shared-memory tiles (`float tile[32][32]`) trigger 32-way bank conflicts on column reads across `32` 4-byte banks; fix via `+1` padding (`tile[32][33]`) or XOR swizzling (`cuTe` / Hopper `TMA` swizzle modes). Remember AMD's **`SQ_LDS_BANK_CONFLICT`** measures **stalled cycles**, whereas NVIDIA `l1tex__data_bank_conflicts_pipe_lsu_mem_shared` counts conflict events.
- **Register-Granularity Occupancy Cliff (`W1-M09`, `W1-A08`, `W1-F04`):** Chasing `100%` SM occupancy with aggressive `--maxrregcount` spills registers to local memory (`l1tex__t_sectors_pipe_lsu_mem_local_op_{ld,st}`), often running slower than `~50%` occupancy with high `ILP` and zero spills. Conversely, crossing an allocation boundary by **1 single register** (`64 → 65` regs/thread on `sm_90`) drops resident warps by **`25.0%` relative (`50.0% → 37.5%`)**.

#### `W1-F04` — NVIDIA Hopper (`sm_90`) SM Occupancy & Register-Granularity Cliff

$$R_{\text{warp}} = \left\lceil \frac{R_{\text{thread}} \cdot 32}{256} \right\rceil \cdot 256, \quad W_{\text{regs}} = 4 \cdot \left\lfloor \frac{16384}{R_{\text{warp}}} \right\rfloor, \quad B_{\text{active}} = \min\!\left(32,\; \left\lfloor\frac{64}{W_{\text{blk}}}\right\rfloor,\; \left\lfloor\frac{W_{\text{regs}}}{W_{\text{blk}}}\right\rfloor,\; \left\lfloor\frac{S_{\text{SM}}}{\lceil S_{\text{blk}}/128\rceil \cdot 128}\right\rfloor\right)$$

On `sm_90` (`64` max warps/SM, `32` max blocks/SM, `4` SMSPs × `16,384` regs, `256`-reg unit, `228 KiB` configurable smem, `128 B` unit) with `256` threads/block ($W_{\text{blk}}=8$) and `48 KiB` smem/block: `64` regs/thread yields `4` blocks (`32` warps, `50.0%` occupancy), while `65` regs/thread rounds $R_{\text{warp}}$ from `2048` to `2304` and drops to `3` blocks (`24` warps, `37.5%` occupancy — a **`25.0%` relative drop**).

```python
# W1-F04 executable verification (Python 3 stdlib)
import math

def sm90_occupancy(threads_per_block, regs_per_thread, smem_bytes_per_block, smem_per_sm=228 * 1024):
    warps_per_block = math.ceil(threads_per_block / 32)
    blocks_by_warps = 64 // warps_per_block
    regs_per_warp = math.ceil((regs_per_thread * 32) / 256) * 256 if regs_per_thread else 0
    blocks_by_regs = ((16384 // regs_per_warp) * 4) // warps_per_block if regs_per_warp else 32
    smem_alloc = math.ceil(smem_bytes_per_block / 128) * 128 if smem_bytes_per_block else 0
    blocks_by_smem = (smem_per_sm // smem_alloc) if smem_alloc else 32
    active_blocks = min(32, blocks_by_warps, blocks_by_regs, blocks_by_smem)
    active_warps = active_blocks * warps_per_block
    return active_blocks, active_warps, active_warps / 64

b64, w64, occ64 = sm90_occupancy(256, 64, 48 * 1024)
b65, w65, occ65 = sm90_occupancy(256, 65, 48 * 1024)
assert (b64, w64) == (4, 32) and math.isclose(occ64, 0.50, rel_tol=1e-9)
assert (b65, w65) == (3, 24) and math.isclose(occ65, 0.375, rel_tol=1e-9)
assert math.isclose((occ64 - occ65) / occ64, 0.25, rel_tol=1e-9)
```

---

## 2. GPU Dense Roofline, Hierarchical Roofline & KV-Cache Block Slack

### 2.1 Dense GPU Roofline (`W1-M08`, `W1-P03`, `W1-P04`, `W1-F02`)

**Hierarchical GPU Roofline** (Yang et al., *CPE* 2020 `10.1002/cpe.5547`, `W1-P03`; Hopper empirical dissection by Luo et al., IEEE IPDPS 2024 `10.1109/IPDPS57955.2024.00064`, `W1-P04`) evaluates `Compute SOL%` (`sm__throughput.avg.pct_of_peak_sustained_elapsed`) and `Memory SOL%` (`gpu__compute_memory_throughput.avg.pct_of_peak_sustained_elapsed`) across **L1/Shared, L2, and HBM separately** (a kernel can saturate L2 while HBM looks idle). When *both* `Compute SOL%` and `Memory SOL%` sit below `< 60%`, the kernel is **latency-bound** (low occupancy, short launches, warp stalls, sync barriers) rather than balanced.

> **Authoritative Dense-Peak & Datasheet-vs-Sustained Bandwidth Rules (`W1-F02`):**
> 1. **NEVER divide dense models by `2:4` structured-sparsity marketing peaks** (`1,979 TFLOP/s` FP16 on H100/H200 or `4,500 TFLOP/s` BF16 on B200) — doing so silently halves reported utilization. Authoritative NVIDIA SXM dense Tensor Core peaks are **`989.0 TFLOP/s` FP16/BF16** (`1,979.0 TFLOP/s` FP8) on H100/H200 and **`2,250.0 TFLOP/s` dense BF16** on B200.
> 2. **Peak Datasheet BW ≠ Measured Sustained BW:** `3.35 TB/s`, `4.80 TB/s`, and `8.00 TB/s` are **theoretical datasheet peak HBM bandwidths**, NOT measured sustained bandwidths. Always calibrate empirical attainable HBM bandwidth (e.g., BabelStream / `ncu` roofline) on target hardware and power caps before judging how close a kernel is to its physical memory ceiling.

#### `W1-F02` — Dense GPU Tensor Core vs Peak Datasheet HBM3/HBM3e Roofline (`H100`, `H200`, `B200`)

$$I^* = \frac{\Pi_{\text{TC,dense}}}{\beta_{\text{HBM,peak}}}, \qquad I_{\text{GEMM,16b}}(M, N, K) = \frac{2MNK}{2(MK + KN + MN)} = \frac{MNK}{MK + KN + MN}, \qquad P_{\max}(I) = \min\!\big(\Pi_{\text{TC,dense}},\; \beta_{\text{HBM,peak}} \cdot I\big)$$

| Accelerator | Dense FP16/BF16 Peak ($\Pi_{\text{16b}}$) | Dense FP8 Peak ($\Pi_{\text{FP8}}$) | Peak Datasheet HBM BW ($\beta_{\text{HBM,peak}}$) | 16-Bit Ridge Point ($I^*_{\text{16b}}$) | FP8 Ridge Point ($I^*_{\text{FP8}}$) | Decode (`M=1`, `K=N=4096`) Ceiling | Prefill (`M=512`, `K=N=4096`) Ceiling |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **NVIDIA H100 SXM5** | **`989.0 TFLOP/s`** | `1,979.0 TFLOP/s` | `3.35 TB/s` (HBM3 peak) | **`295.22 FLOP/B`** (`295.223881`) | `590.75 FLOP/B` | `3.3484 TFLOP/s` (HBM-bound) | `989.0 TFLOP/s` (Compute-bound) |
| **NVIDIA H200 SXM** | **`989.0 TFLOP/s`** | `1,979.0 TFLOP/s` | `4.80 TB/s` (HBM3e peak) | **`206.04 FLOP/B`** (`206.041667`) | `412.29 FLOP/B` (`412.291667`) | `4.7977 TFLOP/s` (**`1.4328×`** vs H100) | `989.0 TFLOP/s` (`1.00×` vs H100) |
| **NVIDIA B200 SXM** | **`2,250.0 TFLOP/s`** *(dense BF16; half of `4,500` sparse)* | `4,500.0 TFLOP/s` *(dense FP8)* | `8.00 TB/s` (HBM3e peak) | **`281.25 FLOP/B`** (`281.250000`) | `562.50 FLOP/B` | `7.9961 TFLOP/s` (**`2.3881×`** vs H100) | `2,250.0 TFLOP/s` (Compute-bound, `409.6 > 281.25`) |

```python
# W1-F02 executable verification (Python 3 stdlib)
import math

peak_fp16, peak_fp8, peak_b200_bf16 = 989.0, 1979.0, 2250.0  # dense TFLOP/s
bw_h100, bw_h200, bw_b200 = 3.35, 4.80, 8.00                 # theoretical peak TB/s

ridge_h100_fp16 = peak_fp16 / bw_h100
ridge_h200_fp16 = peak_fp16 / bw_h200
ridge_h200_fp8 = peak_fp8 / bw_h200
ridge_b200_bf16 = peak_b200_bf16 / bw_b200

gemm_ai_16b = lambda M, N, K: (2.0 * M * N * K) / (2.0 * (M * K + K * N + M * N))
ai_decode = gemm_ai_16b(1, 4096, 4096)
ai_prefill = gemm_ai_16b(512, 4096, 4096)

p_h100_dec = min(peak_fp16, bw_h100 * ai_decode)
p_h200_dec = min(peak_fp16, bw_h200 * ai_decode)
p_b200_dec = min(peak_b200_bf16, bw_b200 * ai_decode)
p_h200_pre = min(peak_fp16, bw_h200 * ai_prefill)
p_b200_pre = min(peak_b200_bf16, bw_b200 * ai_prefill)

assert math.isclose(ridge_h100_fp16, 295.223881, rel_tol=1e-6)
assert math.isclose(ridge_h200_fp16, 206.041667, rel_tol=1e-6)
assert math.isclose(ridge_h200_fp8, 412.291667, rel_tol=1e-6)
assert math.isclose(ridge_b200_bf16, 281.25, rel_tol=1e-9)
assert math.isclose(ai_decode, 0.999512, rel_tol=1e-6) and math.isclose(ai_prefill, 409.6, rel_tol=1e-9)
assert math.isclose(p_h200_dec / p_h100_dec, 1.432836, rel_tol=1e-6)
assert math.isclose(p_b200_dec / p_h100_dec, 8.00 / 3.35, rel_tol=1e-9)
assert math.isclose(p_h200_pre, 989.0) and math.isclose(p_b200_pre, 2250.0)
```

### 2.2 KV-Cache Capacity & PagedAttention Block-Rounding Slack (`W2-F05` ↔ `W10-F01`)

For dense symmetric Key/Value caches, per-token payload scales linearly with layer count $L$, KV-head count $n_{\text{kv}}$, head dimension $d_h$, and value width $b_{\text{kv}}$, while paged allocators (`PagedAttention`, Kwon et al., SOSP 2023 `10.1145/3600006.3613165`) reserve fixed $B_{\text{blk}}$-token physical blocks per active sequence, creating internal tail-block fragmentation slack:

$$k_{\text{tok}} = 2 \cdot L \cdot n_{\text{kv}} \cdot d_h \cdot b_{\text{kv}}, \qquad M_{\text{logical}} = k_{\text{tok}} \sum_{i} L_i, \qquad M_{\text{reserved}} = k_{\text{tok}} \cdot B_{\text{blk}} \sum_{i} \left\lceil \frac{L_i}{B_{\text{blk}}} \right\rceil, \qquad M_{\text{slack}} = M_{\text{reserved}} - M_{\text{logical}}$$

- **Worked PagedAttention Block-Slack Verification (`W2-F05`):** With $L = 2$ layers, $n_{\text{kv}} = 2$ KV heads, $d_h = 4$ values/head, and $b_{\text{kv}} = 2\text{ B}$/value: $k_{\text{tok}} = 2 \times 2 \times 2 \times 4 \times 2 =$ **`64 B/token`**. Two sequences of lengths `[3, 5]` (`8` logical tokens) hold **`512 B`** of logical payload; with `4`-slot blocks (`1 + 2 = 3` blocks = `12` slots), physical block reservation is **`768 B`**, leaving **`256 B` unused tail slack** (one full 4-token block = `256 B`; empty sequence = `0 B`).
- **Physical Footprint Caveat:** This formula bounds dense KV payload bytes only; real GPU memory reservation also reflects tensor/pipeline sharding, prefix-cache block sharing (`RadixAttention`), asymmetric K/V widths (`MLA`), quantization scale tensors, and block-table/allocator metadata. For full-scale `Llama-3.1-70B` GQA/FP8/MLA sizing (`320.0 KiB/tok`, `2.50 GiB/seq`, `B_max = 56 → 112`, `W10-F01`), see [07-frameworks/ai-llm-serving.md](./07-frameworks/ai-llm-serving.md).

```python
# W2-F05 executable verification: PagedAttention dense KV payload & block slack (Python 3 stdlib)
import math

def kv_paged_bytes(layers: int, kv_heads: int, head_dim: int, bytes_per_val: int, lengths: list[int], block_tokens: int):
    per_tok = 2 * layers * kv_heads * head_dim * bytes_per_val
    logical = per_tok * sum(lengths)
    reserved = per_tok * block_tokens * sum(math.ceil(n / block_tokens) for n in lengths)
    return per_tok, logical, reserved, reserved - logical

assert kv_paged_bytes(2, 2, 4, 2, [3, 5], 4) == (64, 512, 768, 256)
assert kv_paged_bytes(2, 2, 4, 2, [4], 4) == (64, 256, 256, 0)
assert kv_paged_bytes(2, 2, 4, 2, [0], 4) == (64, 0, 0, 0)
# Cross-check Llama-3.1-70B GQA FP16 per-token payload (W10-F01): 320.0 KiB/tok
assert kv_paged_bytes(80, 8, 128, 2, [1], 16)[0] == 320 * 1024
```

---

## 3. Real-Time Graphics Frame Pacing & WebGPU Metrology (`W1-M15`, `W1-A09`, `W2-F01`, `W2-F02`, `W2-F09`)

GPU rendering pipelines execute asynchronously behind deep CPU–GPU command queues across Vulkan (`vkCmdWriteTimestamp2` + `VK_KHR_performance_query`), DirectX 12 (`ID3D12QueryHeap`), Metal (`MTLCounterSampleBuffer` / `MTL4CounterHeap`), and W3C WebGPU (`timestamp-query`):

1. **Vulkan `timestampValidBits` Modular Wraparound (`W2-F01`):** Always inspect `VkQueueFamilyProperties::timestampValidBits` (`0` = unsupported on that queue) and `timestampPeriod` (ns/tick). Subtract ticks modulo $2^{b}$: $\Delta t_{\text{ns}} = ((t_{\text{end}} - t_{\text{start}}) \bmod 2^{b}) \cdot p_{\text{ns}}$ (e.g., on an `8`-bit counter at `2 ns/tick`, `start = 250`, `end = 6` wraps to `((6 - 250) % 256) * 2 = 24 ns`). Remember modular subtraction cannot distinguish multiple wraps without an independent duration bound.
2. **Clipped Interval-Union Busy Fraction (`W2-F02`):** Concurrent GPU queues/streams overlap in time. Summing raw kernel durations can exceed `100%` of the observation window — clip every activity interval to $[W_{\text{lo}}, W_{\text{hi}}]$ and take their **set union** before dividing by window duration (e.g., overlapping intervals `[1, 5)` and `[3, 7)` inside `[0, 8)` have raw duration sum `8 ms` (`100%` illusion) but true union busy duration `6 ms` = **`0.75` busy fraction**).
3. **PresentMon `1%`/`0.1%` Low FPS vs Nearest-Rank `p99` (`W2-F09`):** Always publish frame-time distributions in **milliseconds** AND explicitly define your `1% Low` convention. Averaging the slowest $q$ fraction of frames (`1000 / mean(slowest q)`, CVaR/tail-mean convention) differs sharply from nearest-rank `p99`: on `1,000` frames (`990 × 10 ms`, `9 × 40 ms`, `1 × 100 ms`), the slowest `10` frames average `46 ms` giving **`1% Low = 21.74 FPS`** (`0.1% Low = 10.0 FPS`), whereas nearest-rank **`p99` is `10.0 ms` (`100 FPS`)** because index `990` sits at the boundary of the fast frames!
4. **WebGPU `100 µs` Quantization (`W1-A09`):** To prevent cross-origin timing side channels, default browsers quantize `WebGPU timestamp-query` outputs to `65.5–100 µs` plateaus (`65,536 ns` / `100 µs` in Chrome/Dawn unless `#enable-webgpu-developer-features` is enabled in isolated lab runs). Under default settings, sub-quantum regressions appear identical unless compute passes are batched to exceed `100×` the quantum.
5. **Non-Stalling 3-Frame Ring Buffers (`W1-M15`, `W1-A09`):** Calling `vkDeviceWaitIdle`, `glFinish`, or synchronous `mapAsync` / `device.queue.onSubmittedWorkDone` per frame drains the command queue and turns throughput testing into pipeline-flush latency. Always allocate a **ring of `>= 3` in-flight timestamp query buffers** and read back frame $t-2$ while submitting frame $t$.
6. **`SwiftShader` CI Tiering & On-Demand Frame Capture:**
   - **Tier 1 (PR CI — `SwiftShader` Software Rasterizer, `W7-A11`, `W7-M15`):** Run deterministic functional rendering and a **3-cycle GPU resource leak check** (asserting zero leaked textures, buffers, or pipelines). **NEVER gate wall-clock FPS or shader latency on `SwiftShader`.**
   - **Tier 2 (Hardware GPU Lab):** Measure real GPU pass timings (3-frame ring buffers) and frame-time `1%`/`0.1%` lows (`W8-M11`, in ms, never arithmetic-mean FPS).
   - **On-Demand Frame Debuggers:** Trigger **`RenderDoc v1.47`** (`W8-T11`, `MIT`), **`Metal System Trace`** (`W1-T12`, auditing `AGX` TBDR partial renders), **`Microsoft PIX`** (`W8-T17`), **`AMD RGP v2.7.1`** (`W1-T08`), or **`Nsight Graphics`** (`W8-T18`) strictly as diagnostic capture artifacts when a Tier 2 regression fires.

```python
# W2-F01, W2-F02, W2-F09 executable verification (Python 3 stdlib)
import math, statistics
from itertools import pairwise

# W2-F01: Vulkan timestampValidBits wraparound
elapsed_ns = ((6 - 250) % (2 ** 8)) * 2
assert elapsed_ns == 24

# W2-F02: Clipped interval-union busy fraction vs summed durations
def union_busy(intervals, lo, hi):
    pts = sorted({lo, hi} | {t for a, b in intervals for t in (a, b) if lo < t < hi})
    return sum(b - a for a, b in pairwise(pts) if any(x <= a < y for x, y in intervals))

raw_sum = sum(b - a for a, b in [(1, 5), (3, 7)])
busy_ms = union_busy([(1, 5), (3, 7)], 0, 8)
assert raw_sum == 8 and busy_ms == 6 and math.isclose(busy_ms / 8.0, 0.75)

# W2-F09: 1%/0.1% Low FPS (tail mean) vs nearest-rank p99
frames = [10.0] * 990 + [40.0] * 9 + [100.0] * 1
low_1pct_fps = 1000.0 / statistics.fmean(frames[-10:])
low_01pct_fps = 1000.0 / statistics.fmean(frames[-1:])
p99_nearest_rank = frames[math.ceil(0.99 * len(frames)) - 1]
assert math.isclose(low_1pct_fps, 21.73913043, rel_tol=1e-6)
assert math.isclose(low_01pct_fps, 10.0) and p99_nearest_rank == 10.0
```

---

## 4. Distributed ML Training Performance Metrology (`W10-M09`, `W10-M10`, `W10-T10`–`T15`, `W10-F03`)

### 4.1 `MFU` vs `HFU` & Long-Context `6ND` Drift (`W10-M09`, `W10-P10`, `W10-A04`, `W10-F03`)

For a dense Transformer ($N$ non-embedding parameters, $L$ layers, hidden size $h$, global batch $B$ sequences of length $s$, $D_{\text{step}} = Bs$ tokens/step, step duration $t_{\text{step}}$, $G$ GPUs at dense peak $F_{\text{peak}}$):

$$\text{MFU}_{\text{6ND}} = \frac{6 N D_{\text{step}} / t_{\text{step}}}{G \cdot F_{\text{peak}}}, \qquad \text{MFU}_{\text{exact}} = \frac{(6 N D_{\text{step}} + c_{\text{attn}} L B s^2 h) / t_{\text{step}}}{G \cdot F_{\text{peak}}}, \qquad \text{HFU}_{\text{ckpt}} = \frac{(8 N D_{\text{step}} + \tfrac{4}{3} c_{\text{attn}} L B s^2 h) / t_{\text{step}}}{G \cdot F_{\text{peak}}}$$

where $c_{\text{attn}} = 6$ (causal-masked FlashAttention) or $c_{\text{attn}} = 12$ (full non-causal Megatron/PaLM convention, `W10-P10`). **Two mandatory guards (`W10-A04`):** (1) **`HFU` includes activation-checkpointing recomputation (`HFU > MFU`)** — e.g., `PaLM 540B` (`46.2%` MFU vs `57.8%` HFU) — so never publish `HFU` as `MFU`; (2) dropping the quadratic attention term $O(L B s^2 h)$ at `64k` context severely understates true MFU (`W10-F03`), while sparse MoE models must substitute $N_{\text{active}} \ll N_{\text{total}}$.

#### `W10-F03` — `70B` Training `MFU` vs `HFU` on `128× H100 SXM5` (`989.0 TFLOP/s` Dense BF16)

With $N = 70\times 10^9$, $L = 80$, $h = 8{,}192$, $D_{\text{step}} = 2{,}097{,}152$ tok/step (`2M` tok):
- **Case A (Short context, $s = 4{,}096, B = 512, t_{\text{step}} = 18.0\text{ s}$):** $\text{MFU}_{\text{6ND}} = 38.65\%$, causal-exact $\text{MFU}_{\text{exact,causal}} = 40.14\%$ (attention = `3.69%`), non-causal $\text{MFU}_{\text{exact,nc}} = 41.62\%$, full-checkpointing **$\text{HFU}_{\text{ckpt,nc}} = 55.49\%$** (`+13.87 pp` above non-causal MFU).
- **Case B (Long context, $s = 65{,}536, B = 32, t_{\text{step}} = 30.0\text{ s}$):** $\text{MFU}_{\text{6ND}}$ falls to **`23.19%`**, whereas true causal-exact $\text{MFU}_{\text{exact,causal}}$ is **`37.42%`** — causal attention is **`38.03%`** of model FLOPs (a **`14.23 pp` `6ND` underestimation**!).

```python
# W10-F03 executable verification (Python 3 stdlib)
import math

N, L, h, G, F_peak = 70e9, 80, 8192, 128, 989e12  # dense BF16 H100 SXM5
cluster_peak = G * F_peak

def training_util(B: int, s: int, t_step: float) -> dict[str, float]:
    D = B * s
    f_6nd = 6.0 * N * D
    f_attn_causal = 6.0 * L * B * (s ** 2) * h
    f_attn_nc = 12.0 * L * B * (s ** 2) * h
    f_hfu_ckpt_nc = 8.0 * N * D + 16.0 * L * B * (s ** 2) * h
    return {
        "mfu_6nd": (f_6nd / t_step) / cluster_peak,
        "mfu_causal": ((f_6nd + f_attn_causal) / t_step) / cluster_peak,
        "mfu_nc": ((f_6nd + f_attn_nc) / t_step) / cluster_peak,
        "hfu_ckpt_nc": (f_hfu_ckpt_nc / t_step) / cluster_peak,
        "attn_share": f_attn_causal / (f_6nd + f_attn_causal),
    }

ca = training_util(512, 4096, 18.0)
cb = training_util(32, 65536, 30.0)
assert math.isclose(ca["mfu_6nd"], 0.386545, rel_tol=1e-5) and math.isclose(ca["hfu_ckpt_nc"], 0.554922, rel_tol=1e-5)
assert math.isclose(cb["mfu_6nd"], 0.231927, rel_tol=1e-5) and math.isclose(cb["mfu_causal"], 0.374230, rel_tol=1e-5)
assert math.isclose(cb["attn_share"], 0.380255, rel_tol=1e-5)
```

### 4.2 `NCCL` Collective Overlap, Training & Kernel Stack (`W10-M10`, `W10-T10`–`T15`, `W2-F11`)

- **Collective Communication Metrics (`W10-M10`):** Across $K$ ranks, track **Overlap Ratio** $T_{\text{comm} \cap \text{comp}} / T_{\text{comm}}$, **Exposed Communication Share** $(T_{\text{comm}} - T_{\text{comm}\cap\text{comp}}) / T_{\text{step}}$, Ring `AllReduce` **Bus Bandwidth** $\text{busbw} = \frac{2(K-1)}{K}\cdot\frac{S}{t}$, pipeline bubbles, and async vs blocking checkpoint stalls (`torch.save` freezes the cluster). **Never profile rank `0` alone:** a thermal throttle, PFC pause, slow dataloader shard, or CPython GC pause on rank $r \ne 0$ shows up on rank `0` solely as unexplained `NCCL` barrier wait!
- **Training & Kernel OSS Stack (Late-2026 Verified):**
  - **`PyTorch Profiler` & `FSDP2`** (`W10-T12`, `pytorch/pytorch v2.15.0` `2026-10-28`, `BSD-3-Clause`): **Archived Repo Notice:** standalone **`pytorch/kineto` was frozen `2026-09-24` and archived `2026-09-28`** (`pytorch/kineto#1571`) and upstreamed directly into `pytorch/pytorch v2.15.0` (`torch/csrc/profiler/kineto`). **Platform Wall:** **`FSDP2`/`NCCL` distributed collectives are Linux-only** (Windows supports local CPU/CUPTI GPU tracing only).
  - **`Holistic Trace Analysis (HTA)`** (`W10-T13`, `facebookresearch/HolisticTraceAnalysis v0.6.1`, `MIT`): Offline multi-rank analyzer computing exact temporal breakdown, compute–communication overlap %, straggler ranks, and critical-path graphs over `PyTorch Profiler` traces.
  - **`OpenAI Triton v3.9.0`** (`W10-T10`, `2026-10-27`, `MIT`): `triton.testing.do_bench` flushes GPU L2 cache to defeat warm-L2 illusions (`W10-A05`). Upstream `triton-lang/triton` README does **not** support native Windows (Windows relies on community forks).
  - **`NVIDIA CUTLASS v4.9.0`** (`W10-T11`, `2026-12-02`, **`MIXED-LICENSE`**): core C++ headers & `cutlass_profiler` are **`BSD-3-Clause`**, **EXCEPT `python/CuTeDSL`** is governed by the proprietary **NVIDIA End User License Agreement (`EULA.txt`)**, and **`skills/cute-dsl-deprecation-migration`** is dual-licensed **`CC-BY-4.0 AND Apache-2.0`**.
  - **`DeepSpeed v0.20.2`** (`W10-T14`, `deepspeedai/DeepSpeed`, `Apache-2.0`, `ZeRO-1/2/3`, `CommsLogger`) and **`NVIDIA Megatron-LM core_v0.20.1`** (`W10-T15`, `BSD-3-Clause`, 3D/CP/EP parallelism).
  - **`KernelBench` `fast_p` Boundary (`W2-F11`):** In automated kernel optimization harnesses (`ScalingIntelligence/KernelBench` `src/kernelbench/score.py`), `fast_p` measures the fraction of tasks that are both functionally correct AND faster than baseline by $> p$. On an empty task set ($n = 0$), `fast_p` is mathematically **undefined (`None`)** — note that pinned `score.py` returns `0`, which must be guarded so empty suites never emit a silent numeric `0` (enforcing the Missing-vs-Zero axiom).

### 4.3 Mandatory Top-Down Accelerator Triage Order

Never launch `ncu` kernel optimization until macro system timelines prove GPU compute dominates end-to-end step time:

```mermaid
flowchart TD
    S1["Step 1: System Timeline First\n(nsys W1-T05 / rocprofv3 / PyTorch Profiler W10-T12 + HTA W10-T13)\nPartition step into Compute vs Exposed Comm vs CPU/Dataloader Idle vs H2D PCIe"]
    S2["Step 2: Exposed CPU / Dataloader Idle Dominates\nAudit with Tachyon / Scalene; replace fork with spawn/forkserver + Arrow/SHM;\ndisable auto cyclic GC + barrier-sync gc.collect across ranks;\npin_memory=True + non_blocking=True; fuse ops via torch.compile / CUDA Graphs"]
    S3["Step 3: Exposed Communication Dominates\nAudit NVLink/PCIe/RDMA topology & busbw;\noverlap via FSDP2 / Megatron-Core / Sarathi chunked prefill;\neliminate straggler ranks (NIC PFC, thermal, GC)"]
    S4["Step 4: Compute Active > 60% ONLY\nRun ncu / rocprof-compute on exclusive (non-MPS) GPU vs Dense Roofline (W1-F02):\nMemory SOL > 75% -> coalescing/quant/batching;\nCompute SOL > 75% -> Tensor Core/FA3;\nBoth < 60% -> warp stalls, register spills, bank conflicts"]

    S1 -->|"Idle / Launch"| S2
    S1 -->|"Exposed NCCL/NIXL"| S3
    S1 -->|"Compute Active > 60%"| S4
```

> **Synchronized Timing Guard (`W10-A05`):** Wrapping asynchronous CUDA or JAX calls in Python `time.perf_counter()` without `torch.cuda.synchronize()` or `jax.block_until_ready()` measures only `~5–20 µs` host dispatch latency. Always bracket GPU kernel microbenchmarks with `torch.cuda.Event(enable_timing=True)` + `torch.cuda.synchronize()` and flush L2 cache (`triton.testing.do_bench`) for memory-bound decode kernels.

---

## 5. On-Device / Edge ML Inference Profiling

Mobile and edge inference couples NPU graph delegation, unified-memory/DMA transfers, OS OOM ceilings (`Jetsam`/`LMKD`), and tight passive-cooling envelopes:

| `0 €` OSS Runtime | Repo, Live-Verified Release & Exact SPDX License | Built-In Profiling & Delegate Diagnostics |
| :--- | :--- | :--- |
| **`ExecuTorch`** | `github.com/pytorch/executorch` · **`v1.6.0` (`2026-11-12`)** · **`BSD-3-Clause`** | AOT `torch.export()` `.pte` runtime targeting Qualcomm Hexagon HTP (`QNN`), MediaTek, Exynos, Apple Core ML/ANE, and Arm Ethos-U; **`ETDump`** profiler isolates per-operator latency and exact NPU delegate partition boundaries vs CPU fallback (`W1-M14`, `W1-A10`). |
| **`LiteRT`** *(formerly TF Lite)* | `github.com/google-ai-edge/LiteRT` (PyPI `ai-edge-litert`) · **`v2.4.1` (`2026-11-28`)** · **`Apache-2.0`** | Compiled Model API with unified NPU acceleration + `LiteRT Quantizer`; model-partition inspection wired directly into Android `Perfetto`/`Macrobenchmark` (`W8-T01`/`W8-T02`) and iOS `Instruments` (`W1-T12`). |
| **`ONNX Runtime`** | `github.com/microsoft/onnxruntime` · **`v1.32.0` (`2026-11-13`)** · **`MIT`** | Cross-platform Execution Provider (`EP`) engine; `sess_options.enable_profiling = True` and `onnxruntime_perf_test` export Chrome/Perfetto JSON traces, and Qualcomm QNN EP (`qnn-profiling-data.csv`) isolates NPU op latency from host tensor copy/quantize overhead. |

**Mandatory On-Device Edge ML Audit Protocol:** Every on-device inference benchmark MUST record four fields simultaneously:
1. **`% ops delegated to NPU`** (flagging silent CPU fallback partitions per `W1-A10`; remember Core ML Compute Plan preferred placement ≠ executed hardware cycles).
2. **`DMA H2D/D2H copy ms`** (quantization/layout-conversion and host↔NPU copy overhead).
3. **Peak `phys_footprint` (iOS) / `PSS` (Android)** (`W2-M01`, verifying zero `Jetsam`/`LMKD` kills during model `mmap`/init — see [04-memory-caches-os-io-network-energy.md](./04-memory-caches-os-io-network-energy.md)).
4. **`10 min` thermal-soak throughput decay** (`<= 15%` sustained degradation target, temperature-gated pre-trial stabilization `<= 32 °C`, `W8-A12`, `W11-A03`).

---

## 6. Reconciled Accelerator & Training Support Matrix

*(Strict 4-code support enum with bare `FULL` cells only; incorporates all cross-model `X1` virtualization, privilege, license, and hardware fixes.)*

| Card / Tool | Linux Bare-Metal | Linux Cloud/KVM VM | Containers/K8s | macOS (Apple Silicon) | Windows | Mobile (iOS/Android) | Browser |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`W1-M08`–`M12` GPU SOL/Occ/Stalls/BW** | `FULL` | `PARTIAL(GPU passthrough/dedicated MIG native; vGPU/MPS distorts counters)` | `PARTIAL(requires admin GPU counter flag / device plugin)` | `PARTIAL(AGX/UMA via Instruments Metal System Trace; no NVIDIA/AMD)` | `PARTIAL(NVIDIA CUDA/Nsight native; AMD ROCm compute profiling, Intel GPA EOL 2025.1, CXL & Apple UMA unavailable)` | `PARTIAL(host-attached Xcode/Snapdragon/RenderDoc counters)` | `UNSUPPORTED(no HW GPU counters)` |
| **`W1-M13` / `W1-T12` Apple `AGX` & `Instruments`** | `PARTIAL(Asahi Linux partial PMU/AGX only; no Instruments)` | `UNSUPPORTED(macOS VMs hide kpc/AGX)` | `UNSUPPORTED(Apple Silicon host only)` | `FULL` | `UNSUPPORTED(non-Apple hardware)` | `HOST-ONLY(profiles iOS/iPadOS via macOS host Xcode/xctrace)` | `HOST-ONLY(profiles Safari/WebKit Metal from macOS host)` |
| **`W1-M14` NPU/TPU `MXU`/DMA/Fallback** | `PARTIAL(Intel/PCIe NPUs; TPU/Trainium cloud-hosted)` | `PARTIAL(Cloud TPU/Trainium specialized VMs only; ANE/HTP unsupported)` | `PARTIAL(requires TPU/Neuron/NPU device plugin passthrough)` | `PARTIAL(Apple ANE via Instruments Core ML; preferred != executed cycles)` | `PARTIAL(Intel NPU via VTune/OpenVINO; QNN on ARM64)` | `PARTIAL(ANE via Xcode; Hexagon HTP via QNN)` | `UNSUPPORTED(WebNN exposes no HW counters)` |
| **`W1-M15` Graphics & WebGPU Timestamps** | `FULL` | `PARTIAL(requires GPU passthrough; software rasterizers distort timing)` | `PARTIAL(requires GPU device mount)` | `PARTIAL(Metal TBDR supports .atStageBoundary only; supportsCounterSampling(.atDrawBoundary)==false)` | `PARTIAL(D3D12/Vulkan queue-type & driver dependent; verify copy-queue support & GetClockCalibration)` | `PARTIAL(iOS Metal .atStageBoundary only; select Android Vulkan queues report timestampValidBits==0)` | `PARTIAL(WebGPU timestamp-query quantized ~65.5–100 us by default)` |
| **`W1-T06` `NVIDIA DCGM v4.7.0` & `NVTX`** | `FULL` | `PARTIAL(passthrough/MIG native; select vGPU profiles restrict fields)` | `PARTIAL(requires privileged host DaemonSet / NVIDIA GPU Operator)` | `UNSUPPORTED(no NVIDIA GPU hardware)` | `PARTIAL(NVTX native; DCGM Linux datacenter only)` | `UNSUPPORTED(no datacenter GPUs)` | `UNSUPPORTED(native GPU telemetry)` |
| **`W1-T07` `AMD rocprofv3`/`rocprof-compute` (`rocm-systems therock-10.2`)** | `FULL` | `PARTIAL(requires PCIe GPU passthrough + ROCm KFD; rocprofv3 beta replay caveats)` | `PARTIAL(requires /dev/kfd + /dev/dri mounts)` | `UNSUPPORTED(no ROCm on macOS)` | `PARTIAL(HIP/ROCm Windows subset; rocprof-compute Linux-primary)` | `UNSUPPORTED(desktop/datacenter AMD GPUs)` | `UNSUPPORTED(native ROCm stack)` |
| **`W1-T10` `OpenXLA XProf` (`v2.23.2` GH / `2.24.3` PyPI)** | `PARTIAL(CPU/GPU CUPTI locally; TPU hardware requires Cloud TPU VM)` | `PARTIAL(requires TPU/GPU passthrough for HW MXU/CUPTI counters)` | `PARTIAL(requires TPU/GPU device plugin for HW MXU/CUPTI counters)` | `PARTIAL(CPU/viewer only; no Cloud TPU)` | `PARTIAL(CPU/viewer subset)` | `UNSUPPORTED(server/cloud XLA stack)` | `HOST-ONLY(web UI viewer for captured XSpace traces)` |
| **`W10-M09` `MFU`/`HFU` & `W10-T10`/`T11`/`T14` (`Triton`/`CUTLASS`/`DeepSpeed`)** | `FULL` | `PARTIAL(requires physical GPU passthrough / NVIDIA or ROCm runtime)` | `PARTIAL(requires physical GPU passthrough / NVIDIA or ROCm Container Toolkit)` | `PARTIAL(Apple Silicon unified-GPU MFU peak varies thermally; CUDA tools unsupported)` | `PARTIAL(single-node CUDA/CUTLASS works; upstream Triton & distributed DeepSpeed Linux-primary)` | `UNSUPPORTED(datacenter GPU training stack)` | `UNSUPPORTED(datacenter GPU training stack)` |
| **`W10-T12` `PyTorch Profiler` (`v2.15.0`, upstreamed Kineto)** | `FULL` | `PARTIAL(requires physical GPU passthrough for CUPTI/ROCm traces)` | `PARTIAL(requires physical GPU passthrough / NVIDIA or ROCm Container Toolkit)` | `PARTIAL(CPU/MPS profiling only; no CUPTI CUDA trace)` | `PARTIAL(local CPU/CUPTI GPU trace only; FSDP2/NCCL distributed collectives are Linux-only)` | `PARTIAL(ExecuTorch ETDump trace tooling)` | `UNSUPPORTED(native C++/Python runtime)` |

---

## Cross-Links

- **CPU Silicon, PMU & Binary Foundations:** [02-silicon-binary-compiler-formal.md](./02-silicon-binary-compiler-formal.md)
- **GPU Power (`NVML >= 10 s`), Embodied Carbon (`SCI`) & `$/goodput`:** [04-memory-caches-os-io-network-energy.md](./04-memory-caches-os-io-network-energy.md)
- **Statistical Rigor, Pareto Frontiers & `N >= 59` NI Floors:** [05-scientific-methodology-and-statistics.md](./05-scientific-methodology-and-statistics.md)
- **Python Dataloader (`fork` CoW, `CPython 3.14.5` GC, `Tachyon`, `Scalene`):** [06-languages/dynamic-scripting.md](./06-languages/dynamic-scripting.md)
- **LLM Inference Serving (`TTFT`/`TPOT`/`ITL`), KV-Cache (`W10-F01`), RAG & Vector DBs:** [07-frameworks/ai-llm-serving.md](./07-frameworks/ai-llm-serving.md)
- **Real-Time Games, 3D Graphics & Mobile Frame Pacing (`BP-09`):** [07-frameworks/mobile-desktop-games.md](./07-frameworks/mobile-desktop-games.md)
- **AI / ML / GPU E2E Blueprint (`BP-07`):** [08-e2e-app-blueprints/python-ai-gpu.md](./08-e2e-app-blueprints/python-ai-gpu.md)
- **Complete OSS Tool Catalog & Archived Quarantine:** [09-oss-tools-catalog.md](./09-oss-tools-catalog.md)
- **Playbooks, Disambiguations & Benchmarking Crimes:** [11-playbooks-disambiguations-and-crimes.md](./11-playbooks-disambiguations-and-crimes.md)
