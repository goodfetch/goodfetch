[← Wiki Index](README.md) | [Live Sources](SOURCES.md) | [Methodology](METHODOLOGY.md) | [Glossary](GLOSSARY.md)

# Anti-Bot Wiki Changelog & Per-Domain Freshness Tracker

> **Purpose:** Single source of truth for **when each Wiki domain was last audited or watched**, **which Goodfetch commit was audited**, **what changed upstream**, and **which Goodfetch engineering or governance measures were triggered**. Maintained automatically on every [`/antibot-watch`](../../../../.agents/skills/antibot-watch/SKILL.md) cycle (including zero-delta checks) and every deep refresh.
>
> **Conventions:** All timestamps are UTC (`YYYY-MM-DD` for full-day deep audits; `YYYY-MM-DDTHH:MMZ` for watch cycles). Never backdate or bump a domain's `Last Verified Watch` unless its sources were actually checked in that run. Keep all prose strictly in English with zero AI authorship/attribution lines.

---

## 1. Per-Domain Freshness Matrix

| ID | File / Scope | Last Deep Audit | Last Verified Watch (UTC) | Last Mode | Goodfetch Commit Audited | Next Scheduled Watch / Trigger |
|---|---|---|---|---|---|---|
| **01** | [01-standards-bot-auth-governance.md](01-standards-bot-auth-governance.md) | `2026-12-08` | `2026-12-08T18:09Z` | `quick` | `8422b1fd` | `2026-12-15` (weekly) · `2027-02-01` (Bing `__usage_ai-training`) |
| **02** | [02-network-tls-quic-http-fingerprinting.md](02-network-tls-quic-http-fingerprinting.md) | `2026-12-08` | `2026-12-08T18:09Z` | `quick` | `8422b1fd` | `2026-12-15` (weekly) · `2027-03-15` (Chrome ECDSA P-256 CA policy) |
| **03** | [03-browser-fingerprinting-consistency.md](03-browser-fingerprinting-consistency.md) | `2026-12-08` | `2026-12-08T18:09Z` | `quick` | `8422b1fd` | `2026-12-15` (weekly Chrome/Firefox bi-weekly cycle) |
| **04** | [04-automation-protocols-cdp-leaks.md](04-automation-protocols-cdp-leaks.md) | `2026-12-08` | `2026-12-08T18:09Z` | `quick` | `8422b1fd` | `2026-12-15` (weekly V8 inspector commits) |
| **05** | [05-behavioral-biometrics-deception.md](05-behavioral-biometrics-deception.md) | `2026-12-08` | `2026-12-08T18:09Z` | `quick` | `8422b1fd` | `2026-12-15` (weekly) |
| **06** | [06-ip-reputation-proxy-infrastructure.md](06-ip-reputation-proxy-infrastructure.md) | `2026-12-08` | `2026-12-08T18:09Z` | `quick` | `8422b1fd` | **`2026-12-14`** (Alarum/NetNut Tel Aviv §198A hearing) · `2026-12-30` (Alarum AGM) |
| **07** | [07-antibot-vendors-waf-challenges.md](07-antibot-vendors-waf-challenges.md) | `2026-12-08` | `2026-12-08T18:09Z` | `quick` | `8422b1fd` | `2026-12-15` (weekly WAF/PoW changelogs) |
| **08** | [08-counter-techniques-tooling-solvers.md](08-counter-techniques-tooling-solvers.md) | `2026-12-08` | `2026-12-08T18:09Z` | `quick` | `8422b1fd` | `2026-12-15` (weekly OSS forks & TLS crates) |
| **09** | [09-measurement-benchmarking-legal-governance.md](09-measurement-benchmarking-legal-governance.md) | `2026-12-08` | `2026-12-08T18:09Z` | `quick` | `8422b1fd` | **`2026-12-10`** (*Google v. SerpApi* SAC — ADR 0150 trigger) · **`2026-12-11`** (*Reddit* ECF 201) |
| **SRC** | [SOURCES.md](SOURCES.md) | `2026-12-08` | `2026-12-08T18:09Z` | `quick` | `8422b1fd` | `2027-01-08` (monthly full feed-health audit) |

---

## 2. Watch Cycle & Revision History

### [`2026-12-08T18:09Z`] — Quick Watch Cycle #1 (`mode: quick`)

- **Coverage & Feed Health:** `26/26` feeds in [`poll-fast.sh`](../../../../.agents/skills/antibot-watch/scripts/poll-fast.sh) (BGH EN RSS timed out once at 10 s, recovered on retry -> `XIII ZB 18/23`, non-scraping) + Tier-1 RSS/changelogs (Cloudflare Bots/Turnstile/AI Crawl Control, AWS WAF Managed Rule Groups, DataDome, Castle, Mozilla Security Blog, CNIL, KrebsOnSecurity, Lobste.rs, HN Algolia, EPO `EP24812046`, SPDX `v3.29.0`, `github/dmca` PR `#22272`). Unpolled in `quick` mode: key-gated APIs (CourtListener v4.7, USPTO ODP, Reddit OAuth, PISTE Judilibre).
- **Changed (Wiki Updates):**
  - **[Domain 07](07-antibot-vendors-waf-challenges.md):** Added DataDome's `2026-12-08` edge module releases — [Cloudflare Worker module `3.3.0`](https://docs.datadome.co/changelog/cloudflare-worker-module-330) and [Akamai EdgeWorker module `2.6.0`](https://docs.datadome.co/changelog/akamai-edgeworker-module-260) — which now collect **all incoming request headers** (with opt-in exclusion parameters) and, on Cloudflare `3.3.0`, truncate JA3 to 64 chars and drop `CookiesList`.
  - **Wiki Operations:** Created this `CHANGELOG.md` freshness tracker and wired it into [`/antibot-watch`](../../../../.agents/skills/antibot-watch/SKILL.md) and [`poll-fast.sh`](../../../../.agents/skills/antibot-watch/scripts/poll-fast.sh).
- **Verified No-Action / Already Captured:**
  - IETF `webbotauth` (`2026-12-07`) [`draft-kunstmann-webbotauth-initiation-assertion-00`](https://datatracker.ietf.org/doc/draft-kunstmann-webbotauth-initiation-assertion/) confirmed already documented in [Domain 01](01-standards-bot-auth-governance.md).
  - `github/dmca` PR `#22272` (`2026-12-08T17:58Z`) verified as standard copyright notice (`2026-12-07-eccouncil.md`), not §1201 anti-circumvention.
  - AWS WAF Bot Control (`v8.0`), Cloudflare Bots/Turnstile/AI Crawl Control, Castle, Mozilla Security (`2026-11-10`), EDPB (`2026-12-02`), SEC EDGAR Alarum (`6-K` `2026-11-25`), EPO `EP24812046`, and SPDX `v3.29.0`: no material delta since `2026-12-08` baseline.
- **Open Goodfetch Measures Tracked:**
  - **P0 (Owner + Agent):** ADR 0035/0150 placement recheck triggered by *Reddit v. SerpApi* ECF 204 (`2026-12-02`) ahead of *Google v. SerpApi* SAC (`2026-12-10`); land ADR 0150's approved [`wording.toml`](../../../../wording.toml) expansion; fix [`proving-ground/src/online.rs`](../../../../proving-ground/src/online.rs), [`cdp-probe.js`](../../../../proving-ground/pages/access/cdp-probe.js), and [`bot-probe.js`](../../../../proving-ground/pages/access/bot-probe.js) oracle/probe bugs.
  - **P1 (Agent):** Audit egress/HTTP header hygiene against DataDome full-header collection; fix 3 JA4 deviations in [`client_hello.rs`](../../../../proving-ground/src/client_hello.rs); advance `#1624` (`btls`/`wreq-util`) & `#4487` (Chrome `156 -> 158+`); bump `lightpanda` (`1.0.2 -> 1.0.7`), `web-bot-auth` (`0.7.0 -> 0.8.0`), `adblock` (`0.13.3 -> 0.13.6`), `rustls` (`0.23.46 -> 0.23.48`); refresh `proving-ground/src/access/versions.rs` `AS_OF` (`2026-10-19 -> 2026-12-08`) and [`rules.rs`](../../../../crates/goodfetch-collie/src/block_detection/rules.rs) / [`use_signals.rs`](../../../../crates/foxhound/goodfetch-fetch-tier/src/use_signals.rs) / [`payments.rs`](../../../../proving-ground/src/payments.rs).

### [`2026-12-08`] — v1.0 Initial Release (Dual-Model Blind Wiki + Consolidation + Live Source Directory)

- **Added:**
  - Complete 9-domain English reference Wiki ([`01`](01-standards-bot-auth-governance.md)–[`09`](09-measurement-benchmarking-legal-governance.md), [README.md](README.md), [METHODOLOGY.md](METHODOLOGY.md), [GLOSSARY.md](GLOSSARY.md)) built via blind dual-model research (`9x` Neon XHigh + `9x` Astra 6.2 XHigh) and 9 live adversarial cross-audits resolving **96 inter-model discrepancies**.
  - [SOURCES.md](SOURCES.md) (`991` live-verified monitoring URLs across 5 slices: OSS repos & browser/registry APIs, vendor/WAF/standards feeds, 47 researchers + 35 org social accounts with 10 boolean queries & impersonation watchlist, communities/academic venues, legal dockets/SEC/FTC/patent APIs, Do-Not-Poll table, and `2026-12-08`–`2027-03-22` trigger calendar).
  - Manual refresh skill [`/antibot-watch`](../../../../.agents/skills/antibot-watch/SKILL.md) (`disable-model-invocation: true`) with zero-auth parallel poller [`poll-fast.sh`](../../../../.agents/skills/antibot-watch/scripts/poll-fast.sh) (`26/26` feeds live in `<1 s`).
- **Fixed & Consolidated (Stage 5):**
  - Reconciled 10+ inter-chapter drifts (*FP-Inconsistent* Table 5 `44.56%`/`52.93%`, Cap `Apache-2.0`, Anubis `Ed25519` default, GoAway `v0.7.0`, `ghost-cursor` `MIT`/`ISC`, Chrome 2-week cadence since M153, Ovobrowser docs-only MIT with no C++ source, Cursory `2,355` paths / PyPI `3.0.0`, AWS Bot Control `v7.0`/`v8.0`, Proxyway `/feed` 0-item trap, SEC EDGAR clean `User-Agent` rule).
  - Folded surviving empirical & legal material from prior Goodfetch anti-bot research (Oct 8 lab 8-client JA4 matrix, `common-pitfalls §4A` `A1`–`A13`, OSS block-detection rule seeds, AIMultiple/HasData solver benchmarks, full US/EU/DE/FR/CA paywall & cookie-reset authorities + 15-question counsel checklist) before backing up and retiring 3 superseded remote branches (`origin/research/stealth-state-of-the-art`, `paywall-consent-circumvention`, `cookie-reset-legal`) and updating [ADR 0035](../../../../docs/adr/0035-stealth-is-a-settable-catalog-led-by-a-goodfetch-built-chromium.md) and [ADR 0052](../../../../docs/adr/0052-a-wall-allowance-lets-a-person-approve-reading-past-walls-by-generic-means.md) references.

---

## 3. Update Checklist (Every `/antibot-watch` Run)

1. Prepend a new `### [<YYYY-MM-DDTHH:MMZ>] — <Mode> Watch Cycle #<N>` entry at the top of Section 2 using `Added` / `Changed` / `Fixed` / `Verified No-Action` / `Open Goodfetch Measures Tracked`.
2. Update `Last Verified Watch (UTC)` and `Last Mode` in Section 1 **only** for domains actually swept in that run (update `Last Deep Audit` only after a full domain audit).
3. Update `Goodfetch Commit Audited` if local code checks ran against a newer `HEAD`.
4. When a chapter receives substantive edits, also update its top `Verification anchor` date and [README.md](README.md)'s `Snapshot date` and `Master Goodfetch Repository & ADR Reassessment Register`.
