# Performance & Benchmarks Research (`rnd/research/performance-and-benchmarks/`)

This domain holds Goodfetch's canonical performance engineering reference wiki, active benchmark campaigns, architectural performance audits, peak-memory and thread-default studies, and historical performance archive.

> **Product docs vs. R&D research:** Active product benchmark contracts and host metrology rules live in [`docs/root/benchmarks.md`](../../../docs/root/benchmarks.md), [`docs/testing/performance-budgets.md`](../../../docs/testing/performance-budgets.md), [`docs/testing/benchmarking-host-contract.md`](../../../docs/testing/benchmarking-host-contract.md), and ADRs `0025`, `0071`, `0134`, `0138`, `0140`, `0142`, and `0143`. Files in this folder are R&D research and empirical audit records.

---

## 1. Active Goodfetch Performance Audits & Reports (Newest First)

| Date | Document | Scope & Key Findings |
| :--- | :--- | :--- |
| `2026-12-12` | [2026-12-12-perf-architecture-assessment.md](./2026-12-12-perf-architecture-assessment.md) | Consolidated 3-family (4-report) performance & architecture assessment on `40b9b917b5`: unanimous verdict to keep the dual-product/JSON-RPC/Guard architecture, hold `#1932` timed/RSS ceilings pending a pre-M3 sprint, and fix concrete bugs (`TCP_NODELAY`, `check.js` Guard bug, `xtask/src/rss/peak.rs` `RUSAGE_CHILDREN` measurement bug, benchmark fairness defects). |
| `2026-12-12` | [2026-12-12-m1-m2-benchmark-report.md](./2026-12-12-m1-m2-benchmark-report.md) | Quiet-host (`strict-exclusive` Hetzner CCX53) M1 + M2 benchmark campaign on `40b9b917b5`: Proving Ground headroom (`#4690`), `#3143`, `#2205` Foxhound peak memory acceptance (`peak/matched` & `peak/default` across 100p/1k/10k), `#2183` standalone CDP trace, and blocking-thread cap sweeps. |
| `2026-12-09` | [2026-12-09-sota-perf-suite-and-3model-gap-audit.md](./2026-12-09-sota-perf-suite-and-3model-gap-audit.md) | 3-family gap audit of Goodfetch's performance suite (`89` cataloged gaps on `298e8911b2`) benchmarked against the `26`-page Performance Testing Engineering Wiki. |
| `2026-12-03` | [2026-12-03-foxhound-slow-3-audit.md](./2026-12-03-foxhound-slow-3-audit.md) | Active CI integration-test latency audit (`goodfetch-foxhound::it`): root-causes three `>200s` `t2-suite` tests (`exports`, `learned_rules`, `outcomes`) to the default `1s` `politeness.domain.delay` (`~600s` savings by setting `delay: 0`). |
| `2026-11-17` | [2026-11-17-thread-defaults/README.md](./2026-11-17-thread-defaults/README.md) | `#2200` Tokio worker/blocking thread default experiments promoted from `origin/research/thread-defaults` (`2c35d3f0ef`), including unique `8×`/`16×` concurrent Daemon measurements ([`results/`](./2026-11-17-thread-defaults/results/daemon.md) — 7 companion result tables). |
| `2026-11-12` | [2026-11-12-main-base-run.md](./2026-11-12-main-base-run.md) | `#2281` historical `main` baseline (`e720fe376`) across 5 scenarios plus Callgrind `by_module` attribution (`4.125×` Spider instructions). |
| `2026-11-06` | [2026-11-06-spider-gap.md](./2026-11-06-spider-gap.md) | Foundational HTTP-tier gap analysis (`12–14×` Spider wall time, `5×` instructions, `5×` syscalls, `R1`–`R9` Callgrind/strace breakdown). |
| `2026-11-06` | [2026-11-06-browser-gap.md](./2026-11-06-browser-gap.md) | Companion browser-tier gap analysis (`2.4×` slower than `scrapy-playwright`, `4.8×` CPU/page): Session pool defaults (`100` contexts / `13` browsers), ADR 0040 recycling (`43` launches), `57–60` CDP commands/page, and `583 KB` Consent bundle injection. |

### Peak Memory Cluster (`2026-11-06-peak-memory/`)

| Date | Document | Focus |
| :--- | :--- | :--- |
| `2026-11-06` | [2026-11-06-foxhound-peak-memory.md](./2026-11-06-peak-memory/2026-11-06-foxhound-peak-memory.md) | `#2150` GNU-build peak-RSS dissection (`106 MiB` peak: `61 MiB` mimalloc THP, `4.6 MiB` live heap, `0.6 MiB` resident DuckDB). |
| `2026-11-07` | [2026-11-07-peak-memory-cuts.md](./2026-11-06-peak-memory/2026-11-07-peak-memory-cuts.md) | `#2162` musl binary cut measurements (`.init_array.00100` THP disable, static-PIE `DT_RELR`, PGO + order-file -> `29.1`/`32.7`/`35.9 MiB`). |
| `2026-11-07` | [2026-11-07-peak-memory-gap.md](./2026-11-06-peak-memory/2026-11-07-peak-memory-gap.md) | `#2198` final peak-memory synthesis closing the gap to Spider (`workers=2`, `blocking=4`, mimalloc C-malloc, touch-map order-file -> `21.1`/`21.6`/`21.7 MiB`). |
| `2026-11-07` | [sources.md](./2026-11-06-peak-memory/sources.md) | Primary `file:line` source citations (`mimalloc`, Tokio, BOLT, `zig cc`, LLD) and `[probe]` experiments backing `#2198`. |

### Thread Defaults Result Tables (`2026-11-17-thread-defaults/results/`)

- [caps-startup.md](./2026-11-17-thread-defaults/results/caps-startup.md) & [caps-startup-morning.md](./2026-11-17-thread-defaults/results/caps-startup-morning.md)
- [compare-defaults-percore512.md](./2026-11-17-thread-defaults/results/compare-defaults-percore512.md), [compare-defaults-b-percore512-b.md](./2026-11-17-thread-defaults/results/compare-defaults-b-percore512-b.md), [compare-defaults-c-percore512-c.md](./2026-11-17-thread-defaults/results/compare-defaults-c-percore512-c.md), [compare-defaults-c-block512-b.md](./2026-11-17-thread-defaults/results/compare-defaults-c-block512-b.md)
- [daemon.md](./2026-11-17-thread-defaults/results/daemon.md)

---

## 2. Performance Testing Engineering Wiki (`wiki/`)

A `26`-page portable, cross-model-arbitrated (`100` primary-source verdicts) engineering reference wiki covering silicon/PMU metrology, GPU/NPU/AI hardware, OS/memory/I/O/network/energy, statistical methodology & change-point detection, language runtimes, framework blueprints (`BP-01`–`BP-09`), OSS tool catalog (`295` active tools + quarantine wall), industrial case studies, playbooks (`46` disambiguations, `76` benchmarking crimes), glossary (`582` terms), and primary bibliography.

- **Entry Point:** [wiki/index.md](./wiki/index.md)
- **CCX53 KVM Hardware Baseline:** Consolidated into [wiki/01-measurable-dimensions-matrix.md §3.2.1](./wiki/01-measurable-dimensions-matrix.md#321-verified-live-hardware-baseline--hetzner-ccx53-under-kvm-2026-12-04-re-verified-2026-12-05) (extracted from the `2026-12-04` live probe).
- **Executable Blind Cross-Model Review Kit:** [wiki/cross-model-review-kit/README.md](./wiki/cross-model-review-kit/README.md) (`review.mjs`, `12` SHA-256-sealed domain packets `W01`–`W12`, JSON Schema & templates, consolidated Rule-0/Tier-1A–3 rubric in [`arbitration.md`](./wiki/cross-model-review-kit/arbitration.md), and append-only [`arbitration-log.md`](./wiki/cross-model-review-kit/arbitration-log.md); the `4` spoiled Run-A prompts were retired to preserve blind isolation).

---

## 3. Historical Archive (`archive/`)

Superseded syntheses, early pre-implementation surveys, and raw peak-memory scripts/dumps preserved for audit provenance:

| Date | Path | Role & Status |
| :--- | :--- | :--- |
| `2026-12-04` | [archive/2026-12-04-performance-testing-state-of-the-art.md](./archive/2026-12-04-performance-testing-state-of-the-art.md) | Superseded by `wiki/` (Parts II–V) and `2026-12-09-sota-perf-suite-and-3model-gap-audit.md`; unique §1.6 KVM CCX53 hardware baseline extracted into `wiki/01-measurable-dimensions-matrix.md §3.2.1`. |
| `2026-12-04` | [archive/2026-12-04-performance-testing-glossary-and-sources.md](./archive/2026-12-04-performance-testing-glossary-and-sources.md) | 100% absorbed into `wiki/13-glossary.md`, `wiki/14-bibliography-and-sources.md`, and `wiki/11-playbooks-disambiguations-and-crimes.md`. |
| `2026-10-07` | [archive/2026-10-07-benchmark-and-runtime.md](./archive/2026-10-07-benchmark-and-runtime.md) | Early pre-implementation benchmark protocol superseded by `rnd/lab/`, ADRs `0025`/`0071`/`0140`, and the `2026-12-09` audit. |
| `2026-10-07` | [archive/2026-10-07-benchmark-audit-followup.md](./archive/2026-10-07-benchmark-audit-followup.md) | Forensic audit of public competitor benchmark harnesses (`spider-rs@fb0f270d`, `browser-agent-benchmark`, `llm-crawler-benchmarks`). |
| `2026-10-07` | [archive/2026-10-07-stagehand-cdp-latency.md](./archive/2026-10-07-stagehand-cdp-latency.md) | Concise technical note clarifying CDP vs. `connectOverCDP` vs. Stagehand v4 `experimentalBatch()`. |
| `2026-11-06`–`07` | [`archive/peak-memory-raw/`](./archive/peak-memory-raw/) | Raw measurement scripts and `.txt`/`.err` dumps (including `1.41 MB` `order-file.txt`) backing `2026-11-06-peak-memory/` (`2026-11-06-foxhound-peak-memory/`, `2026-11-07-peak-memory-cuts/`, `2026-11-07-peak-memory-gap/`). |
