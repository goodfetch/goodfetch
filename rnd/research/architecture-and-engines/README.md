# Architecture and Engines Research

Durable research, primary-source surveys, and synthesized architecture audits covering Goodfetch's core crawling pipelines, storage and runtime durability, browser drivers and interoperability, Kennel desktop architecture, and workspace-wide structural reviews.

> Everything under `rnd/` informs decisions; authoritative Product contracts live in `docs/adr/` and `GLOSSARY.md`.

## Crawl and Storage (`crawl-and-storage/`)

Core crawler pipeline architecture, filter-list matching, frontier persistence, shared-path cost engineering, sinks catalog, and runtime state semantics.

- [Filter lists: blocking without pause (2026-11-12)](crawl-and-storage/2026-11-12-filter-lists-blocking-without-pause.md) — Blocking ad/tracker filter lists without pausing requests (`ADR 0047`).
- [Cheap rule matching and streaming (2026-11-06)](crawl-and-storage/2026-11-06-cheap-rule-matching-and-streaming.md) — Low-overhead CSS/removal rule evaluation and streaming HTML clean-up.
- [Crawler architectures survey (2026-11-06)](crawl-and-storage/2026-11-06-crawler-architectures/README.md) — Comparative architecture notes across [compiled crawlers](crawl-and-storage/2026-11-06-crawler-architectures/compiled.md), [Crawlee](crawl-and-storage/2026-11-06-crawler-architectures/crawlee.md), [Scrapy](crawl-and-storage/2026-11-06-crawler-architectures/scrapy.md), and [scale crawlers](crawl-and-storage/2026-11-06-crawler-architectures/scale.md).
- [Crawler frontier persistence (2026-11-06)](crawl-and-storage/2026-11-06-crawler-frontier-persistence.md) — Durable frontier storage, crash recovery, and write amplification across crawler engines.
- [Spider main-text extraction (2026-11-06)](crawl-and-storage/2026-11-06-spider-main-text.md) — Direct measurement and code audit of Spider's extraction path.
- Per-unit path architecture (2026-11-01):
  - [Strand A: crawlers](crawl-and-storage/2026-11-01-per-unit-path-architecture/strand-a-crawlers.md)
  - [Strand B: browser automation](crawl-and-storage/2026-11-01-per-unit-path-architecture/strand-b-browser-automation.md)
- [Shared-paths ticket sweep (2026-11-01)](crawl-and-storage/2026-11-01-shared-paths-ticket-sweep/proposal.md) — Shared-path cost-contract sweep proposal and 8 decision memos (`1689`, `1697`, `1712`, `1717`, `attended`, `gate`, `person`, `relay`).
- [Sinks and integrations catalog (2026-10-11)](crawl-and-storage/2026-10-11-sinks-integrations/README.md) — 13-part survey covering files, SQL/document/KV stores, messaging, notification vendors, search/warehouses, lakehouses, vector stores, first-party sinks, integrations, plugins, user pains, and best practices.
- Runtime state durability and coordination (2026-10-10):
  - [Runtime admission](crawl-and-storage/2026-10-10-runtime-state/2026-10-10-runtime-admission.md)
  - [Runtime durability](crawl-and-storage/2026-10-10-runtime-state/2026-10-10-runtime-durability.md)
  - [Runtime leases](crawl-and-storage/2026-10-10-runtime-state/2026-10-10-runtime-leases.md)
- [Language architecture evidence (2026-10-07)](crawl-and-storage/2026-10-07-language-architecture-evidence.md) — Core language and runtime architecture tradeoffs.
- Historical archive (`crawl-and-storage/archive/`):
  - [Workflow and shared SQLite (2026-10-08)](crawl-and-storage/archive/2026-10-08-workflow-and-shared-sqlite.md)
  - [Lab storage engineering (2026-10-07)](crawl-and-storage/archive/2026-10-07-lab-storage-engineering.md)

## Browsers and Drivers (`browsers-and-drivers/`)

Browser protocol behavior, multi-client CDP interoperability, and worker/browser architecture.

- [Driver interoperability (2026-10-14)](browsers-and-drivers/2026-10-14-driver-interop.md) — Measured Chrome 155 and primary-source analysis of lending/borrowing pages across Playwright, Puppeteer, Stagehand, and raw CDP (with [experiment script and raw output](browsers-and-drivers/2026-10-14-driver-interop/)).
- [Stagehand usage analysis (2026-10-10)](browsers-and-drivers/2026-10-10-stagehand-usage.md) — Field patterns and ergonomics of Stagehand browser automation.
- [Engines, workers, and browsers (2026-10-07)](browsers-and-drivers/2026-10-07-engines-workers-browsers.md) — Early architectural framing of browser workers and engine boundaries.

## Kennel (`kennel/`)

Desktop console and native application architecture for Kennel.

- [Kennel on macOS (2026-11-01)](kennel/2026-11-01-kennel-macos.md) — macOS integration, packaging, and engine-client lifecycle.
- [Kennel UI toolkits (2026-11-01)](kennel/2026-11-01-kennel-toolkits.md) — Evaluation of native and cross-platform UI toolkits under Goodfetch's dependency and licensing constraints.

## Architecture Audits and Primary-Source Dossiers (`audits/`)

Synthesized architecture reviews, ADR alignment sessions, workspace entropy mapping, and curated primary-source literature dossiers (newest first).

- [Parallel ADR alignment reviews (2026-12-12)](audits/2026-12-12-adr-alignment-reviews/README.md) — Index and all 16 disjoint ADR-to-spec alignment reviews (`A01`–`A16`).
- [Workspace architecture and entropy map (2026-12-01)](audits/2026-12-01-arch-entropy-map.md) — Unified 4-part post-`#4290` dependency graph, state ownership, and structural-entropy assessment across core engine/Collie, Foxhound, SDKs/MCP/adapters, and tooling/harnesses.
- [Full 3-model architecture and spec review (2026-11-10)](audits/2026-11-10-full-3model-review/consolidation/final-report.md) — Consolidated final report backed by independent reviews from [Fable](audits/2026-11-10-full-3model-review/fable/report.md) ([ADR-by-ADR appendix](audits/2026-11-10-full-3model-review/fable/appendix-adr-by-adr.md), [spec-by-spec appendix](audits/2026-11-10-full-3model-review/fable/appendix-spec-by-spec.md)), [GPT](audits/2026-11-10-full-3model-review/gpt/report.md), and [Opus](audits/2026-11-10-full-3model-review/opus/report.md).
- Architecture review (2026-11-10):
  - [Main architecture review report](audits/2026-11-10-architecture-review/report.md)
  - [Independent verification check](audits/2026-11-10-architecture-review/independent-check.md)
  - [Reassessment](audits/2026-11-10-architecture-review/reassessment.md)
- Curated grilling primary-source literature (2026-11-01):
  - [Per-page crawl cost primary sources](audits/2026-11-01-grilling-sources/per-page-cost-sources.md) — Heritrix, Nutch, StormCrawler, Scrapy, Crawlee, Mercator, IRLbot DRUM, SQLite WAL, group commit, and mimalloc v3.
  - [Continuous and recurring crawl primary sources](audits/2026-11-01-grilling-sources/continuous-crawl-sources.md) — StormCrawler, URLFrontier, Common Crawl `news-crawl`, Nutch, Heritrix 3, Scrapy, and Crawlee.
  - [Continuous crawl round-3 sources (WebSub, feeds, revisit estimators)](audits/2026-11-01-grilling-sources/continuous-crawl-sources-round3.md) — W3C WebSub, Cho & Garcia-Molina change-rate estimators, RSS polling (Miniflux/FreshRSS/NewsBlur), and `<lastmod>` signals.
