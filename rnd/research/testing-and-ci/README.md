# Testing and CI Research

Research notes, primary-source audits, and architecture blueprints covering Goodfetch's test strategy, merge-gate harness, and per-surface test engineering.

Like everything under `rnd/`, these documents are R&D inputs rather than adopted product contracts; normative testing rules live in [`TESTING.md`](../../../TESTING.md), [`docs/testing/`](../../../docs/testing/), and [`docs/adr/`](../../../docs/adr/).

## 1. CI Harness & Merge Gate Architecture

| Document | Date | Scope |
| --- | --- | --- |
| [Merge Gate & Test Harness — Deep Bottleneck Audit](2026-12-02-harness-deep-audit.md) | 2026-12-02 | Measured timing breakdown across full merge-gate passes, top 30 slowest Rust/Vitest/Playwright/Pytest tests, `.strtab` binary bloat findings, FD 8 lock-leak and `test_j046` root causes, and ranked optimization ROI matrix |
| [State-of-the-Art CI & Test Harness Research](2026-12-02-sota-ci-harness.md) | 2026-12-02 | Primary-source survey of `cargo-nextest`, `cargo-insta`, Vitest, Playwright, and `pytest`/`pytest-xdist` capabilities, content-addressed test caching, LPT scheduling, and pitfalls to avoid under ADR 0064 |
| [Architectural Blueprint — Modular Resumable Execution (L1 + L2)](2026-12-02-resume-l1l2-blueprint.md) | 2026-12-02 | Signed Level 1 sub-block caching (`content_key` across Rust, Vitest, Playwright, pytest, smoke journeys, and stress), Level 2 per-test execution journals with ADR 0064 flake auditing, and stress/quarantine amendment breakdown |
| [Merge Gate & Test Harness — Ultimate Consolidated Plan](2026-12-01-ci-gate-ultimate-plan.md) | 2026-12-01 | Owner-approved 5-wave gate optimization plan, calm-host telemetry benchmarks across 12-core and 28-core cgroups, end-to-end duration projections, and spec/ticket dependency map |
| [How Leading Browser-Automation and Crawling Projects Test Themselves](2026-10-22-test-strategy-competitors.md) | 2026-10-22 | Comparative primary-source audit of test suites, hermetic servers, flaky-test policies, coverage, and CI matrices across Playwright, Puppeteer, Selenium, WPT, Chromium, Crawlee (JS/Python), Scrapy, `chromiumoxide`, Colly, and StormCrawler |
| [Test-Strategy Reference Literature](2026-10-22-test-strategy-literature.md) | 2026-10-22 | Primary-source literature survey on suite shapes (pyramid, trophy, honeycomb, SMURF), test sizes, mutation testing, coverage gates, and Rust suite benchmarking |

## 2. Lab Testing Methodology

| Document | Date | Scope |
| --- | --- | --- |
| [Goodfetch Lab — Test and Measurement Engineering](2026-10-07-lab-testing-engineering.md) | 2026-10-07 | Primary-source engineering method for the [measurement lab](../../lab/README.md): independent oracles, conformance, hermetic fixtures, open/closed load, statistics, fault injection, and reproducibility |

## 3. Primary-Source Testing Domain Studies (2026-10-13)

Ten primary-source studies assembled in [`testing-domains-2026-10-13/`](testing-domains-2026-10-13/) to inform Goodfetch's V1 testing architecture across every surface and failure mode:

| Study | Scope |
| --- | --- |
| [Agent Surface Testing](testing-domains-2026-10-13/2026-10-13-agent-surface-testing.md) | Official and standard test tooling for MCP servers (stdio and Streamable HTTP), AI framework adapters, workflow Integrations, agent skills, and agent-driven CLI usage |
| [AI Feature Testing](testing-domains-2026-10-13/2026-10-13-ai-testing.md) | Deterministic testing of Plans, Repair, natural-language actions, schema-validated extraction, Success checks, Agent loops, and Code mode, separated from live-model evaluations |
| [Deterministic Testing](testing-domains-2026-10-13/2026-10-13-deterministic-testing.md) | Replaceable time, randomness, storage, network, and OS services in a multi-process Tokio system; deterministic simulation, crash testing, and test data isolation |
| [Flaky Tests Without Retries](testing-domains-2026-10-13/2026-10-13-flaky-tests.md) | Preventing, detecting, stressing, and quarantining flaky tests without silent retries across `nextest`, Vitest, Playwright Test, and `pytest` |
| [Journey Catalogs & Traceability](testing-domains-2026-10-13/2026-10-13-journeys-traceability.md) | Maintaining stable end-to-end user journey catalogs, test IDs, per-journey seeded data, and CI feature traceability without relying on line-coverage percentages |
| [Rust Test Tooling (2026)](testing-domains-2026-10-13/2026-10-13-rust-test-tooling.md) | Survey of maintained Rust testing tools, versions, platform support (musl Linux, macOS, Windows), CI cost, and suite-speed practices across ten comparable Rust projects |
| [SDK Testing](testing-domains-2026-10-13/2026-10-13-sdk-testing.md) | Testing TypeScript and Python SDK Clients driving a separate native engine over JSON-RPC (Attached and Daemon modes), conformance runners, and runtime smoke suites |
| [Security Testing](testing-domains-2026-10-13/2026-10-13-security-testing.md) | Security testing practice beyond baseline ADR gates: fuzzing, sandbox confinement, SSRF address-encoding parsing experiments, DNS rebinding, and API/MCP security suites |
| [Upgrade & Version-Mismatch Testing](testing-domains-2026-10-13/2026-10-13-upgrade-testing.md) | Testing persisted state/format migrations (`major.minor` compatibility, `upgrade-files`, add-only files) and mixed-version Client/Daemon negotiation |
| [Web Console & Docs Site Testing](testing-domains-2026-10-13/2026-10-13-web-console-testing.md) | Component, integration, E2E, accessibility, visual regression, localization, and docs-site testing for React/Vite developer consoles and Docusaurus |
