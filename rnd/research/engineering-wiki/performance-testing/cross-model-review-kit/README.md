# Unified Blind Cross-Model Adversarial Review Kit — Universal Application Performance Testing

**Edition Cut:** `2026-12-09` · **Completed Blind 2-Family Triangulation:** **Gemini 4 Neon (XHigh)** × **GPT-6.2-Astra (XHigh)** (`100` primary-source-arbitrated divergences across `X1` [`26`] + `X2` [`42`] + `X3` [`32`]: `14` `RUN_A_WINS`, `43` `RUN_B_WINS`, `35` `BOTH_REFINED_MERGED`, `8` `BOTH_WRONG_CORRECTED`) · **Next Frontier Family (e.g., Claude) via `review.mjs`:** Ready (`0/36` formal `review.mjs` intake cells populated).

This unified kit fuses **Run B's zero-dependency executable blind-intake & hash-checked staging CLI (`review.mjs`, 12 domain packets `W01`–`W12`, JSON Schema validation, randomized `A`/`B`/`C` aliasing, SHA-256 receipt sealing)** with **Run A's 4 thematic deep-audit cluster prompts (`prompt-01`–`prompt-04`), Rule-0 Primary-Source Tie-Breaker Hierarchy, and empirically observed cross-model failure-mode catalog**.

Single-model self-review systematically misses training-cutoff blind spots, subtle statistical boundary singularities, mixed-directory license carve-outs, and unchallenged virtualization/privilege walls. Multi-family blind review exposes those defects — **provided reviews remain strictly isolated and every dispute is resolved by primary-source evidence rather than majority vote.**

---

## 1. Current Cross-Model Validation Status (`2026-12-09`)

| Validation Stream | Scope | Status (`2026-12-09`) | Raw Observed Outcome |
| :--- | :--- | :--- | :--- |
| **Blind Run A — Gemini 4 Neon (XHigh)** | Full 24-page wiki + Master Report + Glossary (`V1`/`V2`/`V3` self-hardened) | Completed (`2026-12-09`) | `64/64` Python formulas exit `0`, `203` DOIs, `40` arXiv, `268` GitHub repos, `21/21` `V3` defects/refinements patched. |
| **Blind Run B — GPT-6.2-Astra (XHigh)** | Independent zero-history blind rebuild via Codex CLI (`2` sealed blind internal reviewers) | Completed (`2026-12-09`) | `66` formulas / `112` cases, `2,375` scoped source items, `377` pinned repos, `54` mixed-license locators, `20` internal sealed challenges. |
| **Phase 4 Primary-Source Arbitration (`X1`+`X2`+`X3`)** | Full-corpus cross-model scientific adjudication against live APIs, RFCs, kernel/tool source & Python proofs | Completed (`2026-12-09`) | **`100` adjudicated divergences:** `14` `RUN_A_WINS`, `43` `RUN_B_WINS`, `35` `BOTH_REFINED_MERGED`, **`8` `BOTH_WRONG_CORRECTED`** (all merged into this consolidated wiki). |
| **Formal 3-Family `review.mjs` Campaign (Adding 3rd Family, e.g. Claude)** | `12` domain packets (`W01`–`W12`) × `3` model families × `3` questions (`36` cells / `108` assessments) | Ready (`0/36` formal `review.mjs` cells) | Ready for operator-executed blind intake via `node review.mjs prepare`. See [`observed-status.json`](./observed-status.json) and [`arbitration-log.md`](./arbitration-log.md). |

---

## 2. Unified Kit Contents

### 2.1 Executable Blind-Intake & Staging Harness (`review.mjs` + `12` Domain Packets)

| File | Role & Scope |
| :--- | :--- |
| [`review.mjs`](./review.mjs) | Zero-dependency Node.js CLI (`prepare` / `collect` / `stage`): freezes packets with embedded JSON Schema, generates per-domain cryptographically randomized `A`/`B`/`C` blind aliases (`0700`/`0600`), validates schema & non-empty primary `sources`, blocks session reuse, writes tamper-evident SHA-256 `seals.json`, and stages hash-checked wiki patches without mutating source pages. |
| [`domains.json`](./domains.json) | Canonical manifest of all `12` review domains (`W01`–`W12`), `36` question IDs (`W01-Q1`..`W12-Q3`), and primary wiki target pages. |
| [`packets/W01.md`](./packets/W01.md) – [`packets/W12.md`](./packets/W12.md) | `12` self-contained blind adversarial question packets covering Silicon (`W01`), Accelerators (`W02`), OS/Memory/I/O/Energy (`W03`), Workload/Queueing (`W04`), Inference/Tails/CPD (`W05`), Native/Wasm (`W06`), Managed/GC (`W07`), Dynamic Languages (`W08`), Web/Mobile/Desktop (`W09`), Services/Load/DB/AI (`W10`), Industry/OSS/Agentic (`W11`), and Verification/Handbooks (`W12`). |
| [`return.schema.json`](./return.schema.json) | Draft `2020-12` JSON Schema validated strictly by `review.mjs collect`. |
| [`return.template.json`](./return.template.json) | Copyable reviewer JSON return skeleton. |
| [`receipt.template.json`](./receipt.template.json) | Operator receipt wrapper recording actual `family`, `actual_model`, unique `source_session`, UTC completion time, `fresh_context`, `live_response`, and `packet_sha256`. |
| [`decisions.template.json`](./decisions.template.json) | Machine-readable adjudication schema (`grouped_sha256`, `CONFIRMED` / `CORRECTED` / `REMOVED_HALLUCINATION` / `UNVERIFIED_TAGGED`, sources, dissent, and hash-pinned unique-passage wiki edits). |
| [`arbitration.md`](./arbitration.md) | Detailed 3-way blinded arbitration procedure and question-level working template. |
| [`observed-status.json`](./observed-status.json) | Machine-readable status snapshot recording Phase 4 2-family completion and `0/36` formal `review.mjs` intake status. |
| [`arbitration-log.md`](./arbitration-log.md) | Complete consolidated arbitration log documenting the `100` Phase-4 Gemini × GPT-6.2-Astra verdicts, internal blind challenges, and open 3rd-family intake. |

### 2.2 Thematic Full-Page Adversarial Prompts (`4` Cluster Prompts + Rubric)

For deep full-page critique by a 3rd frontier model family (e.g., Claude) over the consolidated `24`-page wiki alongside (or complementary to) the `12` targeted `review.mjs` packets:

| File | Target Wiki Pages |
| :--- | :--- |
| [`prompt-01-hardware-systems-energy.md`](./prompt-01-hardware-systems-energy.md) | `01`, `02`, `03`, `04` (Silicon, Accelerators, Memory, OS, Storage, Network/PQC, Embedded, Energy/Carbon/FinOps, Observability) |
| [`prompt-02-methodology-statistics-cpd.md`](./prompt-02-methodology-statistics-cpd.md) | `05` (Queueing, Load Models, `CO`, Sketches, Experimental Design, Non-Parametrics, `TOST`/`ROPE`, `EVT`, `mSPRT`/`BOCPD`, `CPD`, Pareto) |
| [`prompt-03-languages-runtimes.md`](./prompt-03-languages-runtimes.md) | `06-languages/systems.md`, `managed-jit-gc.md`, `dynamic-scripting.md` (Native, Managed JIT/GC, Scripting, `LuaJIT`, Extension Runtimes) |
| [`prompt-04-frameworks-ai-blueprints-oss.md`](./prompt-04-frameworks-ai-blueprints-oss.md) | `07-frameworks/*`, `08-e2e-app-blueprints/*`, `09`, `10`, `11` (Frameworks, `BP-01`–`BP-09`, OSS Catalog/Licenses/Quarantine, Cases/Agentic, Playbooks) |
| [`arbitration-rubric-and-ledger.md`](./arbitration-rubric-and-ledger.md) | Rule-0 Anti-Majority-Vote Invariant, Tier 1A/1B/2/3 Primary-Source Hierarchy, `TP_CRITICAL` / `TP_MODERATE` / `FP_REFUTED` / `DEFERRED` rubric, and JSONL ledger schema. |

---

## 3. Running a Blind 3rd-Family / 3-Family Campaign (`review.mjs`)

The CLI uses Node.js standard-library modules only, makes zero network calls, and requires zero billed services. Run from inside `cross-model-review-kit/` with a fresh operator-owned campaign directory:

```bash
# 1. Prepare frozen packets + per-domain randomized A/B/C key (0700/0600 private/)
node review.mjs prepare /absolute/path/to/new-campaign

# 2. Run one fresh, zero-history session per (domain x model family):
#    - Disable project memory, prior summaries, and cross-session retrieval.
#    - Provide ONLY packets/Wnn.md (never send the wiki, arbitration-log, or private/).
#    - Save raw JSON responses into private/returns/Wnn/{claude,codex-gpt,gemini}.json
#      wrapped with receipt.template.json.

# 3. Validate schemas, attestations, session uniqueness, and seal SHA-256 digests:
node review.mjs collect /absolute/path/to/new-campaign

# 4. Arbitrate grouped.json blindly (without private/) using Rule 0 (Primary Evidence
#    Beats Consensus), write decisions.json matching grouped_sha256, and stage edits:
node review.mjs stage /absolute/path/to/new-campaign rnd/research/engineering-wiki/performance-testing
```

### Non-Negotiable Isolation & Epistemic Rules

1. **Zero-History Fresh Sessions:** Launch every `(Model Family × Packet)` pair in an unconnected empty context. Never reuse a session across domains (`review.mjs collect` enforces unique `source_session` IDs).
2. **Rule 0 — Primary Evidence Beats Consensus:** A `1`-of-`3` minority finding backed by Tier-1A/1B proof (live GitHub source/`LICENSE`/API, published RFC/W3C/ISO spec, Crossref article metadata + text, or executable Python counterexample) **overrides** a `2`- or `3`-model majority. Conversely, a unanimous `3`-`0` stale-cutoff claim is ruled **`FP_REFUTED`** once disproved by primary evidence.
3. **Bibliographic Integrity Rule (`X2-D01` / `X2-D38`):** Never equate HTTP `200` or Handle API resolution with verified paper attribution. Verify Crossref `type`, `title`, and `author` directly (e.g., `10.1145/3777884` is an ICPE 2026 proceedings volume; the actual EVT paper inside it is Azuaje & Aguiar 2026, `10.1145/3777884.3797817`).
4. **Epistemic Hygiene:** Zero cosmetic approval badges; zero AI author, co-author, or collaborator trailers in any artifact, edit, or arbitration record; raw factual counts only.
5. **Preserve Prior History & Dissent:** `review.mjs stage` never mutates source wiki pages in place; it emits hash-verified staged copies, `pages.json` before/after digests, and `arbitration-log.json`.

---

## 4. Empirically Proven Cross-Model Failure Modes Guarded by This Kit

The `100`-divergence Phase-4 Gemini × GPT-6.2-Astra arbitration empirically confirmed `6` recurring frontier-model failure classes that future 3rd-family reviews should actively test:

| Failure Class | Concrete Examples Caught in Phase 4 (`2026-12-09`) | Mandatory Arbitrator Defense |
| :--- | :--- | :--- |
| **Kernel / Spec Feature Premature Merging** | Claiming Linux `6.19` merged in-kernel `.sframe` unwinding (`torvalds/linux` `v7.4-rc6` has `UNWIND_USER_TYPE_FP` only; `OTel eBPF Profiler` uses `.eh_frame`), or claiming `OTEP 4719` shares `trace_id` (actually process resource attributes via `mmap`). | Inspect upstream kernel `Makefile`/headers and merged OTEP/RFC text verbatim. |
| **Proceedings-DOI & Handle-200 Rubber-Stamping** | Treating `10.1145/3777884` (proceedings volume) as an article DOI because `doi.org/api/handles` returned HTTP `200` with empty `title: ""`. | Require full Crossref `type` + `title` + `author` verification (`X2-D38`). |
| **Root-License Over-Generalization** | Missing `python/CuTeDSL` NVIDIA EULA inside `BSD-3-Clause` `NVIDIA/cutlass`, `LGPL-2.1`/`LGPL-3.0` inside `DynamoRIO`, `GPL-2.0` `zen-pmu-workaround` inside `MIT` `rr`, `EPL-1.0` core in `jepsen`, `NBomber License Agreement 3.2`, and `4` zero-license research repos (`ctgrind`, `rel_bench`, `RTLF`, `SILENT`). | Inspect root `LICENSE`, `NOTICE`, subdirectory license files, and `project.clj`/`appdata.xml` — never trust GitHub's single top-level SPDX field alone. |
| **Archive Flag ≠ Maintenance & Release-Tag Traps** | Missing `TechEmpower`, `microsoft/typescript-go`, `benchmark.js`, `ROCm/rocprofiler*`, `hs-gauge` archives; treating unarchived `clinicjs/node-clinic` or `ROCm/rocprofiler-compute` (`develop_deprecated`) or EOL `Intel GPA 2025.1` as active; falling for unsorted `/tags` or cron/maintenance GitHub `latestRelease` (`Wasmtime v48.0.11`, `OTP-28.5.0.10`, `DynamoRIO` cronbuild). | Check `archived`, `default_branch`, README maintenance banners, and cross-check GitHub releases against crates.io/PyPI/npm/official feeds. |
| **Platform Matrix & Hardware-Boundary Overclaims** | Claiming `BenchmarkDotNet` CoreCLR disassembly works on macOS or `[HardwareCounters]` works on Linux (Windows 8+ Admin ETW only), marking `LLD --shuffle-sections` cross-format (ELF-only), missing `Coz` macOS ARM64 `kperf` port or `Heaptrack` macOS `HOST-ONLY` GUI, or omitting `MFENCE; RDTSCP` store-visibility rules. | Verify against upstream source guards (`DisassemblyDiagnoser.cs`, `lld/*/Options.td`, `perf_macos.cpp`, Intel SDM Vol. 2). |
| **Specification Boundary & Arithmetic Drift** | `LoAF > 50 ms` vs W3C `>= 50 ms` (`renderStart === 0`); `wrk2` default vs `-B` pipelining (`Samples ≠ Completions`); `0/200` Clopper–Pearson `1.8276%` vs `1.82753%`; `FDR` expectation vs pooled ratio; `E-Divisive` $(\tau, \kappa)$ scan; `KV-cache` `2×` factor. | Reproduce every boundary inequality and equation in standalone Python (`fractions.Fraction` / exact arithmetic) and verify W3C/source code line numbers. |

---

**Navigation:** [← Wiki Index](../index.md) · [12 Verification Ledger & Cross-Model Protocol](../12-verification-ledger-and-cross-model-protocol.md) · [Arbitration Log](./arbitration-log.md) · [Rubric & Ledger](./arbitration-rubric-and-ledger.md)
