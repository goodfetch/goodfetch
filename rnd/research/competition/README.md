# Competitive Intelligence

Competitive analyses, codebase deep dives, capability inventories, and comparative audits covering Foxhound (crawling) and Collie (browser automation).

Entries are ordered newest-first; superseded October 7 baseline surveys live in [`archive/`](archive/). For adopted scope parity decisions see [`docs/adr/0037-v1-scope-matrix.md`](../../../docs/adr/0037-v1-scope-matrix.md); for proving-ground benchmark methodology see [`docs/adr/0025-benchmark-per-verified-result-on-the-proving-ground.md`](../../../docs/adr/0025-benchmark-per-verified-result-on-the-proving-ground.md).

## Canonical studies (newest first)

### 2026-12-12 · Foxhound Comparative Audit (`2026-12-12-foxhound-comparative-audit/`)

Hands-on source and runtime audit comparing Foxhound (`40b9b917b5`) against Firecrawl Local 0.1.1 / self-hosted API, Webclaw 0.7.7, and Spider 2.54.9 / 2.53.9, with controlled delivery, robots, retry, durability, and adapter checks.

| Report | Scope |
| --- | --- |
| [Audit overview and reconciled findings](2026-12-12-foxhound-comparative-audit/README.md) | Review execution record, reconciled findings, and verification summary |
| [Foxhound decision report](2026-12-12-foxhound-comparative-audit/FOXHOUND.md) | Controlling interpretation of per-page work, durability, distribution, and runtime controls |
| [Method and controls](2026-12-12-foxhound-comparative-audit/METHOD.md) | Installations, fixtures, follow-up controls E–H, and what cannot be ranked |
| [Firecrawl vs Foxhound](2026-12-12-foxhound-comparative-audit/FIRECRAWL.md) | Firecrawl Local 0.1.1 and self-hosted API deployments, map/crawl/click controls |
| [Spider vs Foxhound](2026-12-12-foxhound-comparative-audit/SPIDER.md) | Spider 2.54.9 and historical 2.53.9 comparator, robots, and quiet-crawl controls |
| [Webclaw vs Foxhound](2026-12-12-foxhound-comparative-audit/WEBCLAW.md) | Webclaw 0.7.7 CLI/server, format modes, retry recovery, and connector inventory |

### 2026-12-12 · ADR 0037 Competitor Inventory (`2026-12-12-competitor-inventory/`)

Pinned upstream source and documentation refresh of the 22 tools tracked in ADR 0037 plus Webclaw (23rd comparator), cataloging open scope questions (`C1–13`, `B1–10`, `S1–17`, `W1–3`).

| Document | Tools covered |
| --- | --- |
| [Inventory index](2026-12-12-competitor-inventory/README.md) | Baseline parity totals, scope rules, and open question map |
| [Crawlers](2026-12-12-competitor-inventory/crawlers.md) | Spider, Scrapy, Crawlee JS/Python, Firecrawl, Colly, crawlee-rs, PageSift, OpenSpider, crw, crawlberg |
| [Browser tools](2026-12-12-competitor-inventory/browser.md) | Playwright, Puppeteer, chromiumoxide, Stagehand, browser-use, agent-browser |
| [Agents, monitoring, and sources](2026-12-12-competitor-inventory/sources.md) | Crawl4AI, Scrapling, ScrapeGraphAI, Skyvern, changedetection.io |
| [Webclaw](2026-12-12-competitor-inventory/webclaw.md) | Webclaw initial reference review and 29-extractor reconciliation |

### 2026-12-12 · Foxhound & Collie Product Proposal (`2026-12-12-foxhound-collie-proposal/`)

French-language synthesis and 40-workstream prioritization matrix reconciling the December 12 comparative audit with product roadmap choices.

| Document | Scope |
| --- | --- |
| [Foxhound et Collie — proposition (FR)](2026-12-12-foxhound-collie-proposal/proposition-foxhound-collie.md) | Full product proposal, roadmap phasing, and cross-review arbitrations (original French) |
| [Grille des 40 chantiers (CSV, FR)](2026-12-12-foxhound-collie-proposal/grille-foxhound-collie.csv) | Semicolon-delimited 40-item workstream matrix with priorities and references (original French) |

### 2026-12-02 · Open-Source Competitive Landscape

| Document | Scope |
| --- | --- |
| [Open-source competitive landscape](2026-12-02-oss-competitors-landscape.md) | Unified OSS landscape across Foxhound and Collie, mapping adopted ADRs, repository studies, and ecosystem shifts |

### 2026-11-10 · Competitor Codebase Deep Dives (`2026-11-10-competitor-codebase-deep-dives/`)

Architectural source readings conducted for the November 10 architecture review across eight competitor clusters.

| Study | Projects examined |
| --- | --- |
| [Crawlee](2026-11-10-competitor-codebase-deep-dives/crawlee.md) | Crawlee for JavaScript/TypeScript and Crawlee for Python |
| [Firecrawl and fastCRW](2026-11-10-competitor-codebase-deep-dives/firecrawl-crw.md) | Firecrawl self-hosted stack and fastCRW |
| [Playwright and Puppeteer](2026-11-10-competitor-codebase-deep-dives/playwright-puppeteer.md) | Playwright and Puppeteer driver architectures |
| [Rust CDP and agent-browser](2026-11-10-competitor-codebase-deep-dives/rust-cdp.md) | Rust CDP libraries (`chromiumoxide`, `chromey`, etc.) and `agent-browser` |
| [Rust crawlers](2026-11-10-competitor-codebase-deep-dives/rust-crawlers.md) | Four additional Rust crawlers from spec #2212 (`pagesift`, `crawlberg`, `OpenSpider`, `crawlee-rs`) |
| [Scrapy and Colly](2026-11-10-competitor-codebase-deep-dives/scrapy-colly.md) | Scrapy (Python) and Colly (Go) |
| [Spider](2026-11-10-competitor-codebase-deep-dives/spider.md) | `spider-rs/spider` workspace and execution paths |
| [Stagehand and browser-use](2026-11-10-competitor-codebase-deep-dives/stagehand-browseruse.md) | Stagehand v3/v4 and `browser-use` 1.0.0 |

### 2026-11-01 & 2026-11-07 · Rust Ecosystem & Kennel Comparators

| Document | Scope |
| --- | --- |
| [Rust competitors to Foxhound and Collie](2026-11-07-rust-competitors.md) | Sweep of ~150 Rust crawling, browser-driver, and headless-engine projects and the fundamentals they set |
| [Kennel / run-monitor competitors](2026-11-01-kennel-competitors.md) | Tray and run-monitoring UX study (OrbStack, Docker Desktop, Temporal UI, Prefect, Dagster, Apify, ScrapydWeb, k9s) |

### 2026-10-18 · Competitor Codebase Design (`2026-10-18-competitor-codebase-design-notes/`)

Static engineering-quality audit of seven major competitor repositories at mid-October 2026 commits (`tokei`, import graphs, duplication, contracts, and enforcement machinery).

| Document | Scope |
| --- | --- |
| [Synthesis: Competitors are weakest where no tool checks them](2026-10-18-competitor-codebase-design.md) | Cross-project scorecard, duplication findings, and Spider-vs-`STYLE.md` lessons |
| [Browser Use](2026-10-18-competitor-codebase-design-notes/browser_use.md) | `browser-use/browser-use` codebase design study |
| [Crawlee JS](2026-10-18-competitor-codebase-design-notes/crawlee_js.md) | `apify/crawlee` JavaScript/TypeScript design notes |
| [Crawlee Python](2026-10-18-competitor-codebase-design-notes/crawlee_python.md) | `apify/crawlee-python` design notes |
| [Playwright](2026-10-18-competitor-codebase-design-notes/playwright.md) | `microsoft/playwright` design notes |
| [Scrapy](2026-10-18-competitor-codebase-design-notes/scrapy.md) | `scrapy/scrapy` design notes |
| [Spider](2026-10-18-competitor-codebase-design-notes/spider_rs.md) | `spider-rs/spider` design notes |
| [Stagehand](2026-10-18-competitor-codebase-design-notes/stagehand.md) | `browserbase/stagehand` design notes |

### 2026-10-14 to 2026-10-16 · Product Boundaries & Failure Modes

Promoted from `research/*` branches into the main competitive corpus.

| Document | Scope |
| --- | --- |
| [Common pitfalls of browser automation and crawling](2026-10-16-common-pitfalls.md) | 110 primary-source failure modes across browser automation, crawling, state, and delivery |
| [Browser-automation products and their boundary](2026-10-14-browser-automation-products.md) | Capability boundaries and Goodfetch equivalence across browser-automation products |
| [Crawl-framework products and automation plug-ins](2026-10-14-crawl-framework-products.md) | Packaging models and browser-automation plug-in boundaries across crawl frameworks |

## Historical archive (`archive/`)

Initial October 7, 2026 baseline surveys, matrices, and follow-up audits. Retained for historical provenance and ADR citations; prefer the newer studies above for current product state.

| Document | Scope |
| --- | --- |
| [Commercial landscape](archive/2026-10-07-commercial-landscape.md) | 64 commercial, OSS, and cloud players across five segments with pricing units |
| [Browser frameworks and agents](archive/2026-10-07-browser-frameworks.md) | Early survey of Stagehand v4, Browser Use, Skyvern, Steel, AgentQL, and peers |
| [Crawl engines](archive/2026-10-07-crawl-engines.md) | Source audit of Crawlee, Spider, Scrapy, Crawl4AI, Firecrawl, Colly, Katana, and transports |
| [Crawl capability matrix](archive/2026-10-07-crawl-capability-matrix.md) | Frontier, queues, leases, retries, pools, workers, outputs, and licenses |
| [Agent capability matrix](archive/2026-10-07-agent-capability-matrix.md) | Browser primitives, perception, plans, compilation, cache, repair, CLI/MCP |
| [Stagehand / Crawlee / Spider comparison](archive/2026-10-07-stagehand-crawlee-spider-comparison.md) | In-depth comparison of determinism/AI, adaptive HTTP, storage, sessions, and concurrency |
| [Crawlee and Spider contracts follow-up](archive/2026-10-07-crawlee-spider-contracts-followup.md) | Observed queue, retry, storage, frontier, and worker contracts |
| [Stagehand alternatives follow-up](archive/2026-10-07-stagehand-alternatives-followup.md) | Stagehand 4.1.0 contracts, caching, self-heal, and alternatives |
| [Lab competitor shortlist](archive/2026-10-07-lab-competitor-shortlist.md) | Initial lab measurement shortlist and comparison limits |
| [Lab engine evidence](archive/2026-10-07-lab-engine-evidence.md) | Early evidence audit of the three requested engines |
| [Pasted comparison fact-check](archive/2026-10-07-pasted-comparison-fact-check.md) | Fact-check of external claims comparing Crawlee, Stagehand, and `agent-browser` |
