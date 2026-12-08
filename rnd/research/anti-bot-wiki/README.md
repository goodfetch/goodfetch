# Anti-Bot Detection, Bot Management & Web-Access Reference Wiki

> **Snapshot date:** `2026-12-08T18:09Z` ([Changelog & Per-Domain Freshness](CHANGELOG.md)) · **Scope:** Architecture, protocols, standards, detection telemetry, counter-techniques, measurement science, licensing, and legal/governance boundaries · **Status:** R&D reference material (`rnd/` — informs design and engineering; sets no product policy or legal advice).
>
> **How this Wiki was built:** Every domain below was independently investigated in a **blind dual-model research run** (9 dedicated **Gemini 4 Neon XHigh** workers using Exa, Context7, live web search, and public registries + 9 isolated read-only **GPT-6.2 Astra XHigh** workers using live web search), adversarially cross-audited and live-verified against primary sources (**96 inter-model discrepancies resolved live**), consolidated in a final coordinator audit against all prior Goodfetch research (retiring 3 superseded branches), and paired with a dedicated 5-worker live source-intelligence directory ([SOURCES.md](SOURCES.md)) and manual refresh skill ([`.agents/skills/antibot-watch/SKILL.md`](../../../.agents/skills/antibot-watch/SKILL.md)). See [METHODOLOGY.md](METHODOLOGY.md) for the full protocol, reconciliation scorecard, and reusable Master Prompt.

---

## Architecture of the Modern Anti-Bot Stack

Modern web defense has shifted away from single-layer heuristics or standalone CAPTCHA puzzles toward **multi-plane identity, trust, and consistency verification** across the entire request lifecycle:

```mermaid
flowchart TB
    subgraph Governance["Plane 1: Governance, Auth & Monetization"]
        D01["01. Standards & Bot Auth (RFC 9309, RFC 9421 Web Bot Auth, aipref, Privacy Pass, x402)"]
    end

    subgraph Transport["Plane 2: Network, Transport & IP Trust"]
        D06["06. IP Reputation & Proxies (ASN, Residential ML, Spur, Sticky Affinity, Supply Chain)"]
        D02["02. Network & Protocol Fingerprinting (JA4T/JA4L, JA4 TLS/QUIC, PQ/ALPS/ECH, HTTP/2-3, JA4H)"]
    end

    subgraph Execution["Plane 3: Browser Execution, Drivers & Behavior"]
        D03["03. Browser Internals & Consistency (Canvas, WebGL/WebGPU, Workers/OOPIFs, FP-Inconsistent)"]
        D04["04. Automation Protocols & Isolation (CDP Runtime.enable/V8 leaks, BiDi, Juggler, Launch Hygiene)"]
        D05["05. Behavioral Biometrics & Deception (Kinematics, Precursor, Honeypots, AI Labyrinth, Tarpits)"]
    end

    subgraph Market["Plane 4: Platforms, Tooling & Governance"]
        D07["07. Commercial WAFs & PoW Challenges (Cloudflare, Akamai, DataDome, HUMAN, Kasada, AWS, Anubis)"]
        D08["08. Counter-Techniques & Client Tooling (Gen 1-4 Browsers, Relays, Generators, Solvers, Unblockers)"]
        D09["09. Measurement, Licensing & Legal Risk (3-Rung Ladder, Audits, FoxIO JA4+, DMCA 1201, EU/FR)"]
    end

    Governance --> Transport
    Transport --> Execution
    Execution --> Market
    Market -. "Feedback & Live Verdicts" .-> Governance
```

---

## Wiki Directory (9 Domains + Hub + Live Watch)

| Chapter | Domain | Depth | Verified Primary URLs | Live Conflicts Resolved | Headline December 2026 Takeaway |
|---|---|---:|---:|---:|---|
| **[01](01-standards-bot-auth-governance.md)** | **Web Standards, Bot Authentication & Access Governance** | 624 lines | 121 | 9 | Web governance split into 4 planes; IETF Web Bot Auth `-01` uses `sf-dictionary` + `Content-Digest` while Cloudflare edge still requires legacy `sf-string`; `aipref-vocab-08` narrowed to 3 tokens; x402 v2 moved to Linux Foundation (`2026-04-02`). |
| **[02](02-network-tls-quic-http-fingerprinting.md)** | **Network, TCP, TLS/QUIC & HTTP/2–3 Fingerprinting** | 661 lines | 104 | 9 | Chrome (`158` broad / `159` Early Stable) and Firefox (`162.0`) ship atop RFC 9846/9849/10024 and `trust_anchors` (`0xca34`); BoringSSL `0x12e0` is `TLSEXT_TYPE_server_padding`; consolidates Goodfetch's Oct 8 8-client JA4 empirical lab matrix; upstream `btls@main` & `wreq-util@main` unblock `#1624`. |
| **[03](03-browser-fingerprinting-consistency.md)** | **Browser Engine Internals, Client-Side Fingerprinting & Cross-Layer Consistency** | 610 lines | 115 | 10 | Scoped cross-layer consistency replaced raw entropy harvesting; ACM CCS 2026 (24.87M browsers) proves 8–9 OS-segmented metrics drive 80% uniqueness; *FP-Inconsistent* Table 5 proves 44.56% DataDome / 52.93% BotD evasion; M139 SwiftShader removal + WebGPU/WASM SIMD reshape probes. |
| **[04](04-automation-protocols-cdp-leaks.md)** | **Automation Protocols, Driver Surfaces & Browser Isolation** | 528 lines | 99 | 8 | V8 shipped **9 inspector leak patches** in 2026 (fixing Sveba's March Proxy-prototype leak on `2026-07-10`, `ede68f0c6b`), yet `getErrorProperty` non-own fallthrough remains open in Chrome 159; CDP `screenX===clientX` was patched Sept 2025 (`4a0b96d3`); WPT BiDi stands at Chrome 96.7% / Firefox 87.8% / Safari 0.0%. |
| **[05](05-behavioral-biometrics-deception.md)** | **Behavioral Biometrics, Session Dynamics & Active Deception** | 532 lines | 104 | 11 | Cloudflare Precursor (`2026-07-13`) and NeurIPS/mid-2026 studies show structural automation absences (0 ms atomic bursts, dead-center clicks, missing telemetry) catch agents even under human-cursor replay; consolidates operational failure modes `A1`–`A13`; active deception matured across AI Labyrinth, Nepenthes, Iocaine `v3.6.0`, Anubis `v1.29.0-pre1`. |
| **[06](06-ip-reputation-proxy-infrastructure.md)** | **IP Reputation, Proxy Infrastructure & Network Trust** | 526 lines | 141 | 13 | *Beyond RTT* (NDSS '26) showed scheduling drops pure-RTT proxy recall from 99% to 8%; *Exit Signs* (Dec '26) showed <= 64.4% feed overlap; Alarum (NetNut parent) delayed Q2/H1 2026 financials, faces class actions, and parted with CEO (`2026-11-24`); Source (`source.ai`) unified Oxylabs/Decodo/Webshare/Honeygain; Crawlee `v4.0.0` GA shipped `2026-12-03`. |
| **[07](07-antibot-vendors-waf-challenges.md)** | **Commercial Anti-Bot Vendors, WAFs & Challenge Architectures** | 551 lines | 144 | 11 | Enterprise defense formally pivoted to *Bot and Agent Trust Management* with RFC 9421 Web Bot Auth live across 11 ecosystems; AWS WAF Bot Control progressed to `v6.0` (regional WBA) -> `v7.0` -> `v8.0`/`LATEST` (`2026-11-17`); DataDome Edge `3.3.0`/`2.6.0` (`2026-12-08`) collect all incoming HTTP headers; Cap is Apache-2.0 (`capd@4.0.23`); Google legacy `SiteVerify` fails open at `0.9`; catalogs OSS block-detection rule seeds. |
| **[08](08-counter-techniques-tooling-solvers.md)** | **Counter-Techniques, Engine Patching, Solvers & Client Tooling** | 588 lines | 161 | 13 | Bi-weekly Chrome & Firefox cycles widened open Gen-3 fork lag to 3–9 majors (`fingerprint-chromium` 150, Clearcote open 151, Camoufox 159) while commercial cores (Kameleo 159, Dolphin/Multilogin/Octo/AdsPower 158) stay current; hCaptcha withdrawal persisted across 6 mainstream token solvers; `rebrowser-patches` revived (`v1.1.3`); `Ovobrowser` ships no C++ source. |
| **[09](09-measurement-benchmarking-legal-governance.md)** | **Measurement, Benchmarking, Licensing & Legal/Governance Boundaries** | 630 lines | 135 | 12 | **Major legal trigger:** On `2026-12-02` (ECF 204), S.D.N.Y. largely denied Lithuanian Oxylabs's MTD in *Reddit v. SerpApi* on DMCA §1201 extraterritoriality & marketing — **firing Goodfetch ADR 0150's placement recheck trigger**; *Amazon v. Perplexity* (`2026-11-30`, ECF 142) split CFAA between local browsers and cloud-proxied cookie replay; consolidates full EU/FR/DE/US paywall & cookie-reset authority + 15-question counsel checklist. |
| **[SOURCES](SOURCES.md)** | **Live Monitoring & Intelligence Sources Directory** | 930 lines | 991 | — | Machine-pollable catalog of 80+ OSS git repos & browser/registry JSON APIs, 65+ vendor/WAF/standards feeds, 47 individual researchers + 35 org handles (X/Bluesky/Mastodon) with boolean queries & impersonation watchlist, 14 subreddits/HN/Discord/newsletters/academic venues, 13 U.S. federal dockets + EU/FR/DE/SEC/FTC/patent endpoints, Do-Not-Poll traps, and a dated `2026-12-08`–`2027-03-22` calendar. |
| **[CHANGELOG](CHANGELOG.md)** | **Watch History & Per-Domain Freshness Tracker** | 61 lines | 3 | — | Per-domain freshness matrix (`01`–`09` + `SOURCES.md`, last deep audit, last UTC watch, audited Goodfetch commit, next trigger) + reverse-chronological log updated on every `/antibot-watch` run. |
| **[METHODOLOGY](METHODOLOGY.md)** | **Dual-Model Protocol, Scorecard & Master Prompt** | 91 lines | — | — | Blind execution protocol, Arm A vs. Arm B reconciliation scorecard across all 9 domains, Stage 5 consolidation & source-intelligence sweep, and the exact reusable Master Prompt. |
| **[GLOSSARY](GLOSSARY.md)** | **Cross-Domain Technical Glossary** | 86 lines | — | — | Unified definitions and cross-links for ~80 anti-bot, protocol, fingerprinting, challenge, and legal terms. |
| **[`/antibot-watch`](../../../.agents/skills/antibot-watch/SKILL.md)** | **Manual Anti-Bot Watch & Action Skill** *(outside wiki dir)* | Skill + bash poller | 26 live feeds | — | Manual-only (`disable-model-invocation: true`) 4-step watch loop with zero-auth parallel poller ([`poll-fast.sh`](../../../.agents/skills/antibot-watch/scripts/poll-fast.sh), 26/26 feeds in `<1 s`) that diffs live upstream drift against Goodfetch pins/ADRs and proposes concrete Goodfetch measures. |

**Combined Wiki Corpus Totals (14 files):** **6,526 lines** (~1.46 MB) · **5,250 lines** across the 9 domain chapters (**978 unique verified primary HTTPS URLs**) + **930 lines** in [SOURCES.md](SOURCES.md) (**991 unique verified URLs**) + [CHANGELOG.md](CHANGELOG.md) · **1,889 unique verified URLs total** · **26 Mermaid diagrams** · **96 inter-model discrepancies live-resolved** · **0 broken links**.

---

## Seven Structural Paradigm Shifts (Late 2025 – December 2026)

1. **Dual Bi-Weekly Browser Cadences Broke Static Stealth Forks:** Both Chrome (`158` broad Stable / `159` Early Stable on `2026-12-08`) and Firefox (`162.0`, bi-weekly since FF 155 on `2026-09-01`) now ship majors every 14 days. Open C++ stealth forks now lag 3–9 majors behind (`fingerprint-chromium` 150, Clearcote open 151, Camoufox 159), creating an acute security and feature-freshness gap against commercial antidetect cores (Kameleo 159, Dolphin Anty / Multilogin / Octo / AdsPower 158) and pushing CloakBrowser (`0.8.0`, 108 patches) and Clearcote (`158 r71`) behind mandatory keys and online persona signing ([Domain 03](03-browser-fingerprinting-consistency.md), [Domain 08](08-counter-techniques-tooling-solvers.md)).
2. **Defense Formalized into "Bot and Agent Trust Management":** Rather than treating all automation identically, 11 major ecosystems — Cloudflare, AWS WAF (`v6.0`–`v8.0`), Akamai (`2026-12-03` *Signed vs. Signaled*), DataDome (*Agent Trust*), HUMAN (*Verified AI Agent*), Google Cloud Fraud Defense, hCaptcha, Arkose, Fastly, Fingerprint, and Browserbase — now separate cryptographic RFC 9421 Web Bot Auth verification from anonymous heuristic/behavioral scoring, though wire-format drift (`sf-dictionary` in IETF `-01` vs. legacy `sf-string` on Cloudflare edge) remains an interoperability trap ([Domain 01](01-standards-bot-auth-governance.md), [Domain 07](07-antibot-vendors-waf-challenges.md)).
3. **Scoped Cross-Layer Consistency Beat Additive Entropy:** Static fingerprint harvesting is increasingly noisy due to benign instability (IMC 2026), browser vendor anti-fingerprinting (Safari AFP, Firefox ETP/Android 162, Brave 1.93), and Chrome 147's 32 GiB `deviceMemory` ceiling. Modern detectors instead flag contradictions across layers (TCP/JA4T vs. TLS JA4 vs. H2 SETTINGS vs. JS/Worker/OOPIF vs. IP geolocation) and across time (*FP-Inconsistent*, ACM CCS 2026, WebGPU/WASM SIMD probes) ([Domain 02](02-network-tls-quic-http-fingerprinting.md), [Domain 03](03-browser-fingerprinting-consistency.md)).
4. **Driver Stealth Requires Zero-`Runtime` Discipline, Not Patch Whack-a-Mole:** V8 landed 9 separate inspector side-effect patches in 2026 (including `ede68f0c6b` on `2026-07-10` fixing Sveba's March Proxy-prototype leak), yet `getErrorProperty`'s non-own fallthrough remained open in Chrome 159. Not enabling `Runtime`/`Console` remains the only structural defense, alongside W3C WebDriver BiDi (96.7% Chrome / 87.8% Firefox / 0.0% Safari on wpt.fyi) ([Domain 04](04-automation-protocols-cdp-leaks.md)).
5. **Behavioral Biometrics Catch Structural Automation Absences, Not Just Bad Curves:** Cloudflare Precursor (`2026-07-13`) and 2026 academic studies (`arXiv:2605.01247`, NeurIPS 2026 `2605.14786`, `2607.26935`) demonstrate that continuous session telemetry catches AI browser agents even with human-trajectory replay whenever atomic 0 ms press/key bursts, exact-center clicks, or missing ambient events remain ([Domain 05](05-behavioral-biometrics-deception.md)).
6. **Residential Proxy Supply Chains & Pure-RTT Detection Both Fractured:** Following the Jan 2026 IPIDEA disruption and July 2026 FBI/IRS-CI seizure of NetNut (Popa botnet; Alarum CEO departure `2026-11-24`, unfiled Q2/H1 financials, class actions), *Beyond RTT* (NDSS '26) showed timing schedulers collapse pure-RTT proxy recall from 99% to 8%, while *Exit Signs* (Dec '26) proved commercial proxy feeds share <= 64.4% overlap — pushing defenders toward multi-signal IP provenance + JA4T/JA4L + behavioral fusion ([Domain 06](06-ip-reputation-proxy-infrastructure.md)).
7. **2026 Litigation Drew Sharp Architectural Red Lines (US & EU):** *Reddit v. SerpApi* ECF 204 (`2026-12-02`, largely denying foreign proxy/scraper provider Oxylabs's MTD on DMCA §1201 extraterritoriality and marketing) and *Amazon v. Perplexity* ECF 142 (`2026-11-30`, dismissing CFAA claims for local user-operated desktop browsers while allowing cloud-proxied cookie-replay claims to proceed) proved that **architectural placement (local vs. cloud proxy) and marketing wording** directly govern legal exposure, alongside EU EDPB/CNIL mandatory exclusion rules for AI training ([Domain 09](09-measurement-benchmarking-legal-governance.md)).

---

## Master Goodfetch Repository & ADR Reassessment Register

Consolidating every verified drift, codebase defect, and architecture trigger discovered across all 9 domains at repository HEAD (`8422b1fd`, `2026-12-08`):

| Priority | Area / File | Finding Verified Live on `2026-12-08` | Source Chapter |
|---|---|---|---|
| **P0 — Legal Trigger** | [ADR 0035](../../../docs/adr/0035-stealth-is-a-settable-catalog-led-by-a-goodfetch-built-chromium.md), [ADR 0150](../../../docs/adr/0150-the-token-service-and-sensor-data-adapters-join-the-private-component-the-wording-list-grows-and-the-framework-takes-no-solving-logic.md) | **Recheck trigger fired:** S.D.N.Y. ECF 204 (`2026-12-02`) ruled on Oxylabs's MTD in *Reddit v. SerpApi* (largely denying dismissal on DMCA §1201(a)(1)–(2) & marketing). *Google v. SerpApi* SAC is due `2026-12-10` (ECF 64). Also expand [wording.toml](../../../wording.toml) to match ADR 0150's Nov 30 banned-term list. | [Domain 09](09-measurement-benchmarking-legal-governance.md) |
| **P1 — Oracle Defects** | [proving-ground/src/online.rs](../../../proving-ground/src/online.rs) | Two online-oracle bugs: (1) accepts Google legacy `SiteVerify` fail-open `0.9` score instead of requiring `CreateAssessment`; (2) penalizes positive AWS WAF Bot Control labels. Also pin drift in [proving-ground/deploy/](../../../proving-ground/deploy/) (`altcha@1.0.0`, `@cap.js/widget@0.1.26`, `botid@1.5.13`, `cloudflared@2026.10.7`). | [Domain 07](07-antibot-vendors-waf-challenges.md) |
| **P1 — Probe Defects** | `proving-ground/pages/access/cdp-probe.js` & `bot-probe.js` | (1) `cdp-probe.js` relies on the May 2025–patched `Error.stack` getter and emits **false negatives** on pinned Chrome 156–159; (2) `bot-probe.js` silently passes when `getContext('webgl')` returns `null` post-M139 SwiftShader removal; (3) `proving-ground/src/access/versions.rs` freezes `AS_OF = 2026-10-19`. | [Domain 03](03-browser-fingerprinting-consistency.md), [Domain 04](04-automation-protocols-cdp-leaks.md) |
| **P1 — Wire & Protocol Drift** | `request_signing.rs`, `use_signals.rs`, `payments.rs` | (1) `web-bot-auth` pinned at `0.7.0` vs `0.8.0` and omits `Content-Digest` / `@authority;req` on directory proofs; (2) `use_signals.rs` carries obsolete `aipref` token `bulk` and misses `robots.txt` `Content-Usage` + Cloudflare `content-use`; (3) `proving-ground/src/payments.rs` emits v1 x402 field names under `x402Version: 2`. | [Domain 01](01-standards-bot-auth-governance.md) |
| **P1 — JA4 & Relay Unblock** | [proving-ground/src/client_hello.rs](../../../proving-ground/src/client_hello.rs), `#1624`, `Cargo.toml` & engine pins | (1) `client_hello.rs` has 3 FoxIO JA4 spec deviations (over-broad GREASE mask, non-alphanumeric ALPN handling, empty-list SHA-256 instead of `000000000000`); (2) upstream `btls@main` (BoringSSL `427ec40c`) and `wreq-util@main` (Chrome 157 + ML-DSA + `0x12e0` + `0xca34`) already contain the code needed to close `#1624` / `#1175`; (3) live pin drift across `chrome_for_testing` (`156.0.8078.4` vs `158.0.8127.107`), `lightpanda` (`1.0.2` vs `1.0.7`), `wreq` (`=0.16.1` vs `0.16.5`), `adblock` (`0.13.3` vs `0.13.6`), and `rustls` (`0.23.46` vs `0.23.48`). | [Domain 02](02-network-tls-quic-http-fingerprinting.md), [Domain 08](08-counter-techniques-tooling-solvers.md), [SOURCES](SOURCES.md) |
| **P2 — Detection & Input Gaps** | `block_detection/rules.rs`, `human_input`, `proxy/relay.rs`, `identity.rs` | (1) `block_detection/rules.rs` lacks Imperva silent `200 OK`, Akamai `428 sec_cpt`, DataDome, AWS WAF, Kasada/BotID, HTTP 402, and Anubis coverage; (2) 7 micro-behavioral gaps in `human_input` (exact-center clicks, 0 ms press/key bursts, uniform flight, center scroll, i.i.d. hold tremor); (3) `proxy/relay.rs` refuses `https://` proxy upstream asymmetrically vs `egress_relay.rs`; (4) `identity.rs` hardcodes `form_factors: None`; (5) `chromium/surfaces.toml` unpopulated & missing WebGPU/WebCodecs/EME/ISA probes. | [Domain 03](03-browser-fingerprinting-consistency.md), [Domain 05](05-behavioral-biometrics-deception.md), [Domain 06](06-ip-reputation-proxy-infrastructure.md), [Domain 07](07-antibot-vendors-waf-challenges.md) |
| **P2 — Prior Research Corrections** | `origin/research/stealth-state-of-the-art`, [2026-12-02-oss-competitors-landscape.md](https://github.com/goodfetch/goodfetch/blob/main/rnd/research/2026-12-02-oss-competitors-landscape.md) | Corrected: *FP-Inconsistent* Table 5 (44.56% DataDome / 52.93% BotD, transposed in abstract); Teoh et al. USENIX '25 (*Halligan* is solver name); Cap is **Apache-2.0** (not non-SPDX); `tls-client` shifted BSD-4 -> BSD-3 (`v1.18.1`); `Selenium-Driverless` is MIT on git `master` vs modified `CC BY-NC-SA 4.0` on PyPI `1.9.4`; `Ovobrowser` has no C++ patches in repo; `Cursory` is dual `LGPL-3.0-or-later OR GPL-3.0-or-later`; `rebrowser-patches` revived (`v1.1.3`); Dolphin Anty is at Chrome `158` (not `~144`); `got-scraping` EOL. | [Domain 03](03-browser-fingerprinting-consistency.md), [Domain 07](07-antibot-vendors-waf-challenges.md), [Domain 08](08-counter-techniques-tooling-solvers.md), [Domain 09](09-measurement-benchmarking-legal-governance.md) |

---

## Topic Lookup Matrix

| If you are researching... | Start here |
|---|---|
| RFC 9309, Web Bot Auth (RFC 9421), `aipref`, `Content-Signal`, TDMRep, Privacy Pass, x402, Pay-Per-Crawl | [Domain 01](01-standards-bot-auth-governance.md) |
| JA4, JA4T, JA4H, JA4L, GREASE, `X25519MLKEM768`, ALPS, ECH, `0x12e0`, `0xca34`, HTTP/2 `SETTINGS`, HTTP/3 QUIC, `btls` vs `rustls` | [Domain 02](02-network-tls-quic-http-fingerprinting.md) |
| Canvas, WebGL/WebGPU, SwiftShader removal, Audio, Fonts, Codecs, Workers/OOPIF parity, *FP-Inconsistent*, CreepJS/BotD | [Domain 03](03-browser-fingerprinting-consistency.md) |
| `navigator.webdriver`, CDP `Runtime.enable` & 2026 V8 inspector leaks, Sveba Proxy-prototype, WebDriver BiDi, Juggler, launch flags, `X-Client-Data` | [Domain 04](04-automation-protocols-cdp-leaks.md) |
| Mouse/keyboard biometrics, Cloudflare Precursor, session ML, honeypots, Cloudflare AI Labyrinth, Nepenthes, Iocaine, tarpits, soft 404s | [Domain 05](05-behavioral-biometrics-deception.md) |
| Residential/ISP/Mobile IPs, Spur, *Beyond RTT*, *Exit Signs*, sticky sessions, DNS/WebRTC leaks, IPIDEA/NetNut/Alarum 2026, KYC, pricing | [Domain 06](06-ip-reputation-proxy-infrastructure.md) |
| Cloudflare, Akamai, DataDome, HUMAN/PerimeterX, Kasada/BotID, AWS WAF, reCAPTCHA, hCaptcha, Imperva, F5/Shape, Arkose, Anubis/ALTCHA/Cap | [Domain 07](07-antibot-vendors-waf-challenges.md) |
| Camoufox, CloakBrowser, BotBrowser, Clearcote, fingerprint-chromium, Ovobrowser, Patchright, pydoll, `wreq`/`impit`/`curl_cffi`, VLM solvers, unblockers | [Domain 08](08-counter-techniques-tooling-solvers.md) |
| 3-rung measurement ladder, benchmark audits, FoxIO JA4+ patents/licenses, DMCA §1201 (*Reddit/Google v. SerpApi*), CFAA (*Amazon v. Perplexity*), EU/CNIL/AI Act, France CPI/CP, paywall/cookie-reset law | [Domain 09](09-measurement-benchmarking-legal-governance.md) |
| Live monitoring feeds, OSS repos, browser/crate JSON APIs, X/Bluesky/Mastodon accounts, subreddits/Discord/newsletters, academic venues, legal dockets, calendar triggers, `/antibot-watch` refresh loop & watch freshness history | [SOURCES](SOURCES.md), [CHANGELOG](CHANGELOG.md), [`/antibot-watch`](../../../.agents/skills/antibot-watch/SKILL.md) |
