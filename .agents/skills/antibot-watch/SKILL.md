---
name: antibot-watch
description: "Run a concise anti-bot and web-access intelligence watch cycle, diff Goodfetch's codebase and ADRs against live changes, and propose concrete engineering or governance actions."
disable-model-invocation: true
---

# Anti-Bot & Web-Access Watch (`antibot-watch`)

Keep Goodfetch current against upstream browser, TLS/QUIC, CDP/BiDi, WAF/PoW, proxy-network, tooling, and legal/standards changes—and turn deltas into exact, actionable Goodfetch measures.

**Single source of truth:** [`SOURCES.md`](../../../rnd/research/anti-bot-and-web-access/wiki/SOURCES.md) holds all verified URLs, feeds, handles, queries, and Do-Not-Poll/Impersonation traps (never duplicate URLs here); [`CHANGELOG.md`](../../../rnd/research/anti-bot-and-web-access/wiki/CHANGELOG.md) tracks per-domain freshness dates and every watch cycle.

## Scope Modes

Select scope from the user's invocation (default: `quick`):
- **`quick` (weekly / ~5–10 min):** Step 1 script + top P0/P1 vendor changelogs, active legal calendar dates, and high-signal social/community search since each domain's `Last Verified Watch`.
- **`deep` (monthly / release-prep):** Full sweep across all 5 parts of `SOURCES.md` (OSS repos, vendors/standards, X/Bluesky/researchers, subreddits/HN/arXiv/OpenAlex, legal/patents), optionally fanning out parallel read-only researchers.
- **`<topic>` (`tls`, `cdp`, `vendors`, `proxies`, `legal`, `standards`, `benchmarks`):** Step 1 script + targeted sweep of the matching Wiki chapter and `SOURCES.md` slice.

## Steps

### 1. Run Fast Deterministic Feed & Pin-Drift Poll

Execute the helper script to fetch live zero-auth browser/OSS/standards/legal baselines and print Goodfetch's checked-in pins + per-domain freshness side by side:

```bash
.agents/skills/antibot-watch/scripts/poll-fast.sh
```

Then read:
- [`rnd/research/anti-bot-and-web-access/wiki/CHANGELOG.md`](../../../rnd/research/anti-bot-and-web-access/wiki/CHANGELOG.md) (Per-Domain Freshness Matrix + latest watch entry) to get the exact `Last Verified Watch` anchor for each domain in scope;
- [`rnd/research/anti-bot-and-web-access/wiki/README.md`](../../../rnd/research/anti-bot-and-web-access/wiki/README.md) (`Master Goodfetch Repository & ADR Reassessment Register`);
- [`SOURCES.md` Part 5 (Calendar Watch Schedule)](../../../rnd/research/anti-bot-and-web-access/wiki/SOURCES.md#5-exact-calendar-watch-dates--trigger-schedule-2026-12-08--2027-03-22).

**Done when:** Every upstream-vs-local pin delta, stale domain anchor, and watch date reached since the last run is listed.

### 2. Sweep High-Signal Ecosystem Deltas Since Last Verified Watch

Query only changes **newer than each target domain's `Last Verified Watch`** in `CHANGELOG.md` using Exa (`web_search_exa`/`web_fetch_exa`), `search_web`, `curl`, or `gh`:
1. **Vendors & Standards (`SOURCES.md` Part 2):** Cloudflare `bots.xml`/`turnstile.xml`/`ai-crawl-control.xml`, AWS WAF `aws-managed-rule-groups-changelog.html`, DataDome `changelog.rss`, Castle RSS, Chrome Releases / ChromeStatus, Mozilla Security Blog RSS, IETF `webbotauth` & `aipref` Datatracker feeds.
2. **Researchers, X/Bluesky & Communities (`SOURCES.md` Parts 3–4):** Run the relevant boolean queries (`Q1`–`Q10`), HN Algolia API, Lobste.rs multi-tag RSS, *The Web Scraping Club*, *KrebsOnSecurity*, and scoped arXiv API queries (`>=3s` spacing). Never poll accounts on the Impersonation/Do-Not-Poll lists.
3. **Legal, Licenses & Supply Chain (`SOURCES.md` Part 5):** Active U.S. dockets (*Reddit v. SerpApi*, *Google v. SerpApi*, *Amazon v. Perplexity*, *Emmerich*), `github/dmca` §1201 commits, EDPB `publications_en` (final `Guidelines 03/2026`), CNIL RSS, CURIA (`C-250/25`), BGH (`I ZR 281/25`), SEC EDGAR `CIK0001725332.json`, EPO `EP/24812046.json`, and SPDX `licenses.json`.

**Epistemic rules:** Verify every version, date, commit SHA, or ruling against a primary source. Tag vendor claims `*(self-reported)*`, secondary reports `*(secondary)*`, and unverified/unreachable items explicitly. Never run live evasion probes against third-party sites.

**Done when:** Every material post-anchor event across the selected scope is verified with a dated primary URL (or logged as unverified).

### 3. Map Deltas to Exact Goodfetch Code, Tests & ADRs

Check every material finding against the actual local codebase (never rely on memory):
- **Browser & Stealth Pins:** `crates/goodfetch-collie/src/pins.json`, `crates/goodfetch-page/src/version_check/browser-releases.toml`, `crates/foxhound/goodfetch-fetch-tier/src/light_browser/pins.json`, `ADRs 0020, 0035, 0074`.
- **TLS / Relay / Impersonation:** `Cargo.toml` (`btls`, `wreq`, `wreq-util`, `rustls`, `adblock`, `web-bot-auth`), `crates/goodfetch-page/src/egress_relay/`, `proving-ground/src/client_hello.rs`, `ADRs 0042, 0124`.
- **Probes, Oracles & Block Detection:** `proving-ground/src/online.rs`, `proving-ground/pages/access/`, `proving-ground/deploy/`, `crates/goodfetch-collie/src/block_detection/`, `crates/goodfetch-page/src/human_input.rs`, `ADR 0025`.
- **Governance, Preferences & Legal Guardrails:** `wording.toml`, `license-allowlist.toml`, `crates/goodfetch-engine/src/request_signing.rs`, `crates/foxhound/goodfetch-fetch-tier/src/use_signals.rs`, `crates/goodfetch-clean-up-rules/rules/never-block.toml`, `ADRs 0016, 0018, 0044, 0045, 0047, 0048, 0052, 0086, 0150`.

Classify each proposed Goodfetch measure into one of three tiers:
- **P0 (Immediate / Owner Escalation):** Fired ADR legal trigger (e.g., ADR 0150), active CVE/zero-day in pinned browser/TLS crate, false-pass oracle defect, license/patent red flag, or compromised proxy upstream.
- **P1 (Next Engineering Sprint):** Pin drift (`>=2` Chrome majors, `btls`/`wreq-util`/`adblock-rust`/`lightpanda` lag), new WAF block-detection signature, broken CDP/WebGL probe, or wire-format drift (`web-bot-auth`, `aipref`, `x402`).
- **P2 (Watchlist / Backlog):** Emerging Gen-3/Gen-4 competitor, new benchmark suite, academic attack paper not yet deployed in commercial WAFs.

Separate **agent-actionable engineering tasks** (exact files + minimal change + verification command) from **owner-authority decisions** (money/ADR 0076, legal placement/ADR 0150, loosening Quality Register limits).

**Done when:** Every P0/P1 measure names the exact Goodfetch file(s), ADR, concrete change, and verification proof.

### 4. Deliver Action Brief & Update `CHANGELOG.md` / Wiki

1. **Always log the run in [`rnd/research/anti-bot-and-web-access/wiki/CHANGELOG.md`](../../../rnd/research/anti-bot-and-web-access/wiki/CHANGELOG.md)** (even when zero material deltas occur, so freshness stays auditable):
   - Prepend a `### [<YYYY-MM-DDTHH:MMZ>] — <Mode> Watch Cycle #<N>` entry summarizing feed health, deltas found (with primary URLs), negative checks, Wiki updates, and open P0/P1 measures.
   - Refresh `Last Verified Watch (UTC)` and `Last Mode` in the Per-Domain Freshness Matrix **only** for domains actually checked in this run (update `Last Deep Audit` only after a full `deep` pass; update `Goodfetch Commit Audited` if `HEAD` advanced).
2. **Sync Wiki chapters on material deltas:** When substantive upstream changes or resolved drifts occurred, update the affected chapter(s) and their top `Verification anchor`, refresh `Snapshot date` and `Master Goodfetch Repository & ADR Reassessment Register` in [`README.md`](../../../rnd/research/anti-bot-and-web-access/wiki/README.md), and keep all repo prose strictly in English with zero AI attribution (`AGENTS.md`).
3. **Return a concise Watch Brief** containing:
   - `Date Window` (`<prev-watch> -> <now UTC>`) and `Mode` (`quick`/`deep`/`<topic>`).
   - `Pin & Feed Diff Summary` (from Step 1).
   - `Prioritized Goodfetch Measures (P0 / P1 / P2)` table (`Priority | Signal & Primary Source | Impacted Goodfetch Files / ADR | Proposed Concrete Measure | Owner Needed?`).
   - `Skipped / Unreachable Sources` (honest accounting of any blocked, key-gated, or timed-out feed).
