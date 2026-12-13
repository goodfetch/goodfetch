# AI, SDK, and Consumer APIs

Research and contractual API specifications covering developer-facing APIs, multi-language SDK design, agent writability, AI browser frameworks, decision models, LLM providers, web search sources, and code-mode JavaScript sandboxes. All documents here are R&D evidence and design inputs (`rnd/`); adopted architectural decisions live in `docs/adr/`.

## Directory map

| Section | Files | Scope | Key ADRs informed |
|---|---:|---|---|
| [Consumer API](#1-consumer-api-consumer-api) | 5 | Competitor API synthesis + 4 deep-dive evidence files (drivers, AI tools, crawlers, forums) | ADRs 0077–0083, 0085–0086, 0091–0093, 0099–0107, 0116 |
| [SDK Design](#2-sdk-design-sdk-design) | 4 | Multi-language SDK guidelines, agent loops, catalog codegen mapping, model/usage/cost design | ADRs 0077–0079, 0081–0083, 0099–0101 |
| [SDK API Specs](#3-sdk-api-specs-sdk-api-specs) | 18 | Contractual SDK API specs, pain/pitfall matrices, 12 golden scenarios, agent-writability check | ADRs 0077–0083, 0085–0086, 0091–0093, 0099–0107, 0109–0123 |
| [AI and Sandboxes](#4-ai-and-sandboxes-ai-and-sandboxes) | 6 | AI browser frameworks, decision models, Rust LLM crates, web search APIs, JS sandboxes | ADRs 0009, 0011, 0012, 0051 |

---

## 1. Consumer API (`consumer-api/`)

Promoted from `origin/research/consumer-api` (`f7402c3835`).

| File | Date | Summary |
|---|---|---|
| [2026-10-14-consumer-api.md](consumer-api/2026-10-14-consumer-api.md) | 2026-10-14 | Canonical synthesis of consumer APIs across browser drivers, AI browser tools, and crawl frameworks (patterns, ranked likes, ranked developer pains). |
| [ai-browser-automation.md](consumer-api/ai-browser-automation.md) | 2026-10-14 | Deep dive into AI browser automation APIs (Stagehand, Browser Use, Playwright MCP/CLI, Skyvern, Magnitude, etc.) and user pains (`AI-n`). |
| [browser-drivers.md](consumer-api/browser-drivers.md) | 2026-10-14 | Deep dive into browser driver APIs (Playwright, Puppeteer, Selenium, Patchright, Rod, etc.), multi-language porting, and pains (`DRV-Pn`). |
| [crawl-frameworks.md](consumer-api/crawl-frameworks.md) | 2026-10-14 | Deep dive into crawl and scraping framework APIs (Crawlee, Scrapy, Spider-rs, Crawl4AI, Firecrawl, Scrapling) and pains (`CR-6.n`). |
| [forum-evidence.md](consumer-api/forum-evidence.md) | 2026-10-14 | Public developer evidence corpus (Hacker News, Stack Overflow, GitHub) backing the crawl framework and consumer API rankings. |

---

## 2. SDK Design (`sdk-design/`)

Promoted from `origin/research/sdk-design-guidelines`, `origin/research/sdk-agent-loops`, `origin/research/sdk-catalog-mapping`, and `origin/research/sdk-models`.

| File | Date | Summary |
|---|---|---|
| [2026-10-14-sdk-design-guidelines.md](sdk-design/2026-10-14-sdk-design-guidelines.md) | 2026-10-14 | Multi-language SDK design prescriptions from Azure, Stainless, AWS, Rust API Guidelines, and coding-agent studies for thin TS/Python/Rust JSON-RPC SDKs. |
| [2026-10-15-sdk-agent-loops.md](sdk-design/2026-10-15-sdk-agent-loops.md) | 2026-10-15 | Source comparison of 12 agent-loop APIs (caps, streaming, tools, stop reasons, partial outputs) backing ADR 0100. |
| [2026-10-15-sdk-catalog-mapping.md](sdk-design/2026-10-15-sdk-catalog-mapping.md) | 2026-10-15 | 27 verified facts (`A1`–`D6`) for multi-language catalog codegen, reserved keywords, deprecations, and MCP limits backing ADR 0099. |
| [2026-10-15-sdk-models-usage-cost.md](sdk-design/2026-10-15-sdk-models-usage-cost.md) | 2026-10-15 | Model reference syntax (`provider/model`), capability declarations, prompt-cache pricing, and spend limits backing ADR 0101. |

---

## 3. SDK API Specs (`sdk-api-specs/`)

Selectively promoted from `origin/prototype/sdk-api` (`913e3b4a02`). Only the 18 contractual Markdown specs, matrices, golden scenarios, and writability study (with `results-table.md` consolidated as an appendix in `writability/README.md`) are promoted here. Type stubs (`.d.ts`/`.pyi`/`.rs`), raw writability run transcripts (`runs/`, `judgments/`), harness scripts (`bin/`), and raw `results.json` stay archived at Git commit `913e3b4a02`.

### Top-level specs and matrices

| File | Date | Summary |
|---|---|---|
| [README.md](sdk-api-specs/README.md) | 2026-10-15 | Index and shape rules (`S1`–`S4`, `T`) of the SDK API sketch (ADR 0077). |
| [pain-coverage.md](sdk-api-specs/pain-coverage.md) | 2026-10-16 | Full traceability matrix mapping `P01`–`P57` pains and `K01`–`K12` praised patterns to SDK API shapes and ADRs. |
| [pitfalls.md](sdk-api-specs/pitfalls.md) | 2026-10-16 | Catalog of user and driver pitfalls (`U02`–`D07`) linked to `TESTING.md` and the Proving ground (ADRs 0118–0123). |
| [manifest.md](sdk-api-specs/manifest.md) | 2026-10-16 | Contractual manifest of hand-written public members across the TypeScript, Python, and Rust SDKs (ADR 0099). |
| [writability/README.md](sdk-api-specs/writability/README.md) | 2026-10-15 | Agent-writability experiment protocol, summary, 7 API findings (ADR 0117), and [Appendix: Results table](sdk-api-specs/writability/README.md#appendix-results-table) (consolidated from `writability/results-table.md`). |

### Golden scenarios (`sdk-api-specs/scenarios/`)

| File | Date | Summary |
|---|---|---|
| [scenarios/README.md](sdk-api-specs/scenarios/README.md) | 2026-10-16 | Overview and comparison table of all 12 golden scenarios (73 typed failure points). |
| [01-dependent-form.md](sdk-api-specs/scenarios/01-dependent-form.md) | 2026-10-15 | Collie vs Playwright — dependent multi-step form with layout-change check. |
| [02-typed-extract.md](sdk-api-specs/scenarios/02-typed-extract.md) | 2026-10-16 | Collie vs Stagehand — typed structured extraction with cost visibility and local model support. |
| [03-replay-ai-steps.md](sdk-api-specs/scenarios/03-replay-ai-steps.md) | 2026-10-16 | Collie vs Stagehand — frozen Plan replay without calling a model. |
| [04-login-human-pause.md](sdk-api-specs/scenarios/04-login-human-pause.md) | 2026-10-15 | Collie vs Playwright — human login pause (`page.pause`) and headless session reuse. |
| [05-two-page-crawl.md](sdk-api-specs/scenarios/05-two-page-crawl.md) | 2026-10-16 | Foxhound vs Crawlee/Scrapy — two-label crawl with typed Dataset export. |
| [06-mixed-fetch-crawl.md](sdk-api-specs/scenarios/06-mixed-fetch-crawl.md) | 2026-10-16 | Foxhound vs Crawlee/scrapy-playwright — HTTP-first crawl with browser tier escalation. |
| [07-resume-and-retry.md](sdk-api-specs/scenarios/07-resume-and-retry.md) | 2026-10-16 | Foxhound vs Scrapy/Crawlee — crash recovery, resume, and failed-request retry. |
| [08-ai-in-crawl-handler.md](sdk-api-specs/scenarios/08-ai-in-crawl-handler.md) | 2026-10-16 | Collie + Foxhound vs Crawlee — compiled AI extraction inside a crawl handler with model allowance. |
| [09-ai-in-playwright-program.md](sdk-api-specs/scenarios/09-ai-in-playwright-program.md) | 2026-10-16 | Collie vs Stagehand — borrowing an existing Playwright/CDP page for AI verbs (ADR 0114). |
| [10-offline-crawl-tests.md](sdk-api-specs/scenarios/10-offline-crawl-tests.md) | 2026-10-16 | Foxhound vs Scrapy — offline handler and crawl testing via `TestEngine` (ADR 0105). |
| [11-agent-goal.md](sdk-api-specs/scenarios/11-agent-goal.md) | 2026-10-16 | Collie vs Browser Use — bounded `page.agent()` goal with limits and grounded partial output (ADRs 0100, 0117). |
| [12-crawl-in-a-service.md](sdk-api-specs/scenarios/12-crawl-in-a-service.md) | 2026-10-15 | Foxhound vs Scrapy/FastAPI — re-entrant service embedding and `Send` Axum handlers (ADR 0112). |

---

## 4. AI and Sandboxes (`ai-and-sandboxes/`)

Promoted from `origin/research/{ai-browser-frameworks,code-mode-sandboxes,js-sandbox-engines,decision-models,rust-llm-libraries,web-search-sources}`.

| File | Date | Summary |
|---|---|---|
| [2026-10-10-ai-browser-frameworks.md](ai-and-sandboxes/2026-10-10-ai-browser-frameworks.md) | 2026-10-10 | Survey of ~40 AI browser frameworks and services (architectures, security bypasses, user pains, adapters) backing ADRs 0009 and 0011. |
| [2026-10-10-decision-models.md](ai-and-sandboxes/2026-10-10-decision-models.md) | 2026-10-10 | System One decision models (Jev/Clef/Decider/OpenAI Decisions), DOM rankers, vision grounders, and local runtimes (`ort`/`llama-cpp-2`) backing ADR 0009. |
| [2026-10-10-rust-llm-libraries.md](ai-and-sandboxes/2026-10-10-rust-llm-libraries.md) | 2026-10-10 | Audit of Rust LLM provider crates (`aisdk`, `Rig`, `genai`, `liter-llm`, Bedrock/Vertex SDKs) backing ADR 0012. |
| [2026-10-10-web-search-sources.md](ai-and-sandboxes/2026-10-10-web-search-sources.md) | 2026-10-10 | Pricing, terms of service, and deprecations across web search APIs (Anthropic, OpenAI, Gemini, Brave, Exa, Perplexity, Bing/Google CSE retirements) backing ADR 0011. |
| [2026-10-12-code-mode-sandboxes-in-practice.md](ai-and-sandboxes/2026-10-12-code-mode-sandboxes-in-practice.md) | 2026-10-12 | Production survey of code-mode sandboxes (Cloudflare, OpenAI, Anthropic, Monty, goose, Shopify, Figma, CVEs) backing ADR 0051. |
| [2026-10-12-js-sandbox-engines.md](ai-and-sandboxes/2026-10-12-js-sandbox-engines.md) | 2026-10-12 | Empirical Rust/macOS/musl evaluation of embedded JS engines (`rquickjs`, `v8 --jitless`, `deno_core`, `Boa`, entitlements) backing ADR 0051. |
