# Goodfetch Research Knowledge Base

This directory is the domain-structured R&D knowledge base for Goodfetch — covering **Foxhound** (crawling and extraction) and **Collie** (browser automation). It consolidates market studies, competitive intelligence, performance engineering wikis, anti-bot research, engine and driver architecture audits, SDK/API design evidence, test-harness studies, and engineering-method analyses.

> **Boundary note:** Everything under `rnd/` is R&D research, desk evidence, and empirical measurement for design inspiration — it sets no product contract on its own. Authoritative product decisions and repository rules live in [`docs/adr/`](../../docs/adr/), [`GLOSSARY.md`](../../GLOSSARY.md), [`STYLE.md`](../../STYLE.md), [`TESTING.md`](../../TESTING.md), and [`AGENTS.md`](../../AGENTS.md). Retired private legal assessments from October 2026 remain outside the repository per ADR 0150; their public technical and governance conclusions are consolidated in the [Anti-Bot Reference Wiki](anti-bot-and-web-access/wiki/README.md).

## Research Domains

| Domain | Index | Files | Focus |
| --- | --- | ---: | --- |
| **1. Competition** | [`competition/README.md`](competition/README.md) | 47 | Foxhound and Collie competitive landscapes, hands-on comparative audits, codebase deep dives, Rust/OSS competitor reviews, Kennel competitors, and archived Oct 2026 baselines |
| **2. Market & Cloud** | [`market-and-cloud/README.md`](market-and-cloud/README.md) | 38 | 421 coded market demand signals, GTM/marketing strategy, product packaging and positioning, Goodfetch Cloud architecture and unit economics, and hybrid burst design |
| **3. Performance & Benchmarks** | [`performance-and-benchmarks/README.md`](performance-and-benchmarks/README.md) | 169 | Universal Performance Testing Wiki (26 core pages + cross-model review kit), 2026 SOTA performance suite gap audit, M1/M2 benchmark reports, peak-memory and thread-default studies, and historical performance archive |
| **4. Anti-Bot & Web Access** | [`anti-bot-and-web-access/README.md`](anti-bot-and-web-access/README.md) | 16 | Anti-Bot Reference Wiki (14 pages across 9 technical/legal/governance domains), upgrade-edge analysis, and the `/antibot-watch` monitoring workflow |
| **5. Architecture & Engines** | [`architecture-and-engines/README.md`](architecture-and-engines/README.md) | 77 | Crawler pipelines, frontier persistence, filter-list blocking, runtime state and sinks, browser drivers and interop, Kennel desktop architecture, and multi-model architecture reviews |
| **6. AI, SDK & APIs** | [`ai-sdk-and-apis/README.md`](ai-sdk-and-apis/README.md) | 34 | Competitor consumer API evidence, multi-language SDK design guidelines, contractual SDK API specifications with 12 golden scenarios and writability checks, AI browser frameworks, LLM crates, and JS sandboxes |
| **7. Testing & CI** | [`testing-and-ci/README.md`](testing-and-ci/README.md) | 18 | Merge-gate and test-harness deep bottleneck audits, SOTA CI harness research, L1/L2 resume blueprint, test-strategy literature and competitor surveys, and per-surface testing domains |
| **8. Engineering Methods** | [`engineering-methods/README.md`](engineering-methods/README.md) | 21 | Maintainable agent-authored code controls, whole-tree slop audits, task granularity, cross-cutting LLM planning failure studies, agent skills evaluation, and operator tooling |

*File counts include each domain's `README.md` (420 files across the 8 domains, plus this root index).*

## Embedded Reference Wikis & Local Lab

- **[Universal Application Performance Testing Wiki](performance-and-benchmarks/wiki/index.md)** (`performance-and-benchmarks/wiki/`, 26 core pages + cross-model review kit): cross-model triangulated engineering reference covering measurable dimensions, hardware/OS metrology, statistical rigor, language/runtime benchmarks, E2E blueprints, OSS tools catalog, playbooks, 76 benchmarking crimes, verification ledger, glossary, and primary bibliography.
- **[Anti-Bot Reference Wiki](anti-bot-and-web-access/wiki/README.md)** (`anti-bot-and-web-access/wiki/`, 14 pages): nine-domain reference covering web-access governance, TLS/QUIC/HTTP fingerprinting, browser fingerprint consistency, CDP/automation protocol leaks, behavioral biometrics, IP/proxy infrastructure, WAFs and challenges, counter-techniques, measurement/legal governance, methodology, glossary, freshness changelog, and monitored sources (refreshed via [`/antibot-watch`](../../.agents/skills/antibot-watch/SKILL.md)).
- **[Comparative Measurement Lab](../lab/README.md)** (`rnd/lab/`): runnable local benchmark harnesses, competitor fixtures, and October 2026 qualification campaigns ([qualification report](../lab/reports/qualification-2026-10-07.md), [workflow qualification](../lab/reports/workflow-2026-10-08.md)).

## Latest Canonical Entry Points by Domain

| Domain | Canonical Starting Points |
| --- | --- |
| **Competition** | [Foxhound Comparative Audit (2026-12-12)](competition/2026-12-12-foxhound-comparative-audit/README.md) · [OSS Competitive Landscape (2026-12-02)](competition/2026-12-02-oss-competitors-landscape.md) · [Competitor Codebase Design (2026-10-18)](competition/2026-10-18-competitor-codebase-design.md) |
| **Market & Cloud** | [Hybrid Burst (2026-10-24)](market-and-cloud/hybrid-burst/README.md) · [Goodfetch Cloud Architecture & Economics (2026-10-14)](market-and-cloud/cloud-economics/2026-10-14-goodfetch-cloud-architecture-and-economics.md) · [Market Demand Synthesis — 421 Signals](market-and-cloud/demand-421-signals/README.md) |
| **Performance & Benchmarks** | [Performance Testing Wiki (26 pages)](performance-and-benchmarks/wiki/index.md) · [SOTA Perf Suite & 3-Model Gap Audit (2026-12-09)](performance-and-benchmarks/2026-12-09-sota-perf-suite-and-3model-gap-audit.md) · [M1/M2 Benchmark Report (2026-12-12)](performance-and-benchmarks/2026-12-12-m1-m2-benchmark-report.md) · [Perf Architecture Assessment (2026-12-12)](performance-and-benchmarks/2026-12-12-perf-architecture-assessment.md) |
| **Anti-Bot & Web Access** | [Anti-Bot Reference Wiki (14 pages)](anti-bot-and-web-access/wiki/README.md) · [Anti-Bot Upgrade Edges (2026-12-08)](anti-bot-and-web-access/2026-12-08-anti-bot-upgrade-edges.md) |
| **Architecture & Engines** | [Architecture Entropy Map (2026-12-01)](architecture-and-engines/audits/2026-12-01-arch-entropy-map.md) · [Filter Lists: Blocking Without Pause (2026-11-12)](architecture-and-engines/crawl-and-storage/2026-11-12-filter-lists-blocking-without-pause.md) · [Crawler Frontier Persistence (2026-11-06)](architecture-and-engines/crawl-and-storage/2026-11-06-crawler-frontier-persistence.md) · [Driver Interop (2026-10-14)](architecture-and-engines/browsers-and-drivers/2026-10-14-driver-interop.md) |
| **AI, SDK & APIs** | [SDK API Specifications](ai-sdk-and-apis/sdk-api-specs/README.md) · [Consumer API Synthesis (2026-10-14)](ai-sdk-and-apis/consumer-api/2026-10-14-consumer-api.md) · [SDK Design Guidelines (2026-10-14)](ai-sdk-and-apis/sdk-design/2026-10-14-sdk-design-guidelines.md) |
| **Testing & CI** | [Merge Gate & Test Harness Deep Audit (2026-12-02)](testing-and-ci/2026-12-02-harness-deep-audit.md) · [SOTA CI & Test Harness Research (2026-12-02)](testing-and-ci/2026-12-02-sota-ci-harness.md) · [Resume L1/L2 Blueprint (2026-12-02)](testing-and-ci/2026-12-02-resume-l1l2-blueprint.md) |
| **Engineering Methods** | [Maintainable Agent Code Best Practices (2026-11-25)](engineering-methods/2026-11-25-maintainable-agent-code.md) · [Existing Code Slop Pass (2026-11-25)](engineering-methods/2026-11-25-existing-code-slop-pass.md) · [LLM Planning Cross-Cutting Failures (2026-10-31)](engineering-methods/2026-10-31-llm-planning-cross-cutting-failures/report.md) |

## Related R&D Folders

- [`rnd/lab/`](../lab/README.md) — Executable comparative lab, harnesses, and qualification reports.
- [`rnd/proposals/`](../proposals/proposition-goodfetch.md) — Early product and architecture proposals.
- [`rnd/plan/`](../plan/rd-plan.md) — Initial R&D plan.
- [`rnd/adr/`](../adr/0001-runtime-language.md) — Early draft R&D ADRs (superseded by [`docs/adr/`](../../docs/adr/)).
