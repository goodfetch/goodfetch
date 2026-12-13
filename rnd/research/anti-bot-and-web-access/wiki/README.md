# Anti-Bot Detection, Bot Management & Web-Access Reference Wiki

> **Snapshot date:** `2026-12-13T14:27Z` ([Changelog & Per-Domain Freshness](CHANGELOG.md)) · **Scope:** Architecture, protocols, standards, detection telemetry, counter-techniques, measurement science, licensing, and legal/governance boundaries · **Status:** R&D reference material (`rnd/` — informs design and engineering; sets no product policy or legal advice).
>
> **How this Wiki was built:** Every domain below was independently investigated in a **blind dual-model research run** (9 dedicated **Gemini 4 Neon XHigh** workers using Exa, Context7, live web search, and public registries + 9 isolated read-only **GPT-6.2 Astra XHigh** workers using live web search), adversarially cross-audited and live-verified against primary sources (**96 inter-model discrepancies resolved live**), consolidated in a final coordinator audit against all prior Goodfetch research (retiring 3 superseded branches), and paired with a dedicated 5-worker live source-intelligence directory ([SOURCES.md](SOURCES.md)) and manual refresh skill ([`.agents/skills/antibot-watch/SKILL.md`](../../../../.agents/skills/antibot-watch/SKILL.md)). See [METHODOLOGY.md](METHODOLOGY.md) for the full protocol, reconciliation scorecard, and reusable Master Prompt.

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
| **[`/antibot-watch`](../../../../.agents/skills/antibot-watch/SKILL.md)** | **Manual Anti-Bot Watch & Action Skill** *(outside wiki dir)* | Skill + bash poller | 26 live feeds | — | Manual-only (`disable-model-invocation: true`) 4-step watch loop with zero-auth parallel poller ([`poll-fast.sh`](../../../../.agents/skills/antibot-watch/scripts/poll-fast.sh), 26/26 feeds in `<1 s`) that diffs live upstream drift against Goodfetch pins/ADRs and proposes concrete Goodfetch measures. |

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

Consolidating every verified drift, codebase defect, and architecture trigger tracked across all 9 domains at repository HEAD (`3b5471df`, `2026-12-13`):

| Priority | Area / File | Finding Verified Live on `2026-12-13` | Source Chapter |
|---|---|---|---|
| **P0 — Legal Recheck Recorded** | [ADR 0150](../../../../docs/adr/0150-the-token-service-and-sensor-data-adapters-join-the-private-component-the-wording-list-grows-and-the-framework-takes-no-solving-logic.md) | **Owner-approved `2026-12-13` recheck recorded:** Reviewed *Reddit v. SerpApi* ECF 204 (`2026-12-02`; Oxylabs answer extended to `2027-01-13`, ECF 205; SerpApi stood on counterclaim opposition, ECF 206, `12-11`) and *Google v. SerpApi* Second Amended Complaint (`ECF 65`, `2026-12-10`; response due `2027-01-11`). All ADR 0150 controls (`wording.toml`, `remote_fetch_vendor`, Cloud cookie-replay boundary, zero public solver adapters) are enforced on `main`; Private-component placement holds unchanged pending `2027-01-11`/`2027-01-13` filings. | [Domain 09](09-measurement-benchmarking-legal-governance.md) |
| **P1 — Browser & Runtime Pins** | [`pins.json`](../../../../crates/goodfetch-collie/src/pins.json) (`#4487`), [`Cargo.toml`](../../../../Cargo.toml), [`light_browser/pins.json`](../../../../crates/foxhound/goodfetch-fetch-tier/src/light_browser/pins.json), [`altcha.rs`](../../../../proving-ground/src/online/altcha.rs) | (1) `#4487` (`chrome_for_testing` `156.0.8078.4` vs CfT `159.0.8154.59` / Win Early `160.0.8195.19`) scheduled in Overlord Batch 3; (2) fresh Dec 9–11 upstream releases: `web-bot-auth` `0.8.0 -> 0.9.0` (breaking `-01` / fail-closed multi-line headers / `#[non_exhaustive]`), `adblock` `0.13.6 -> 0.13.7` (stale hash-index fix + live RustSec `serde_json 1.0.157`), `lightpanda` `1.0.7 -> 1.0.8` (Maglev/fragment/CDP fixes; monitor `1.0.9-rc1`), proving-ground `altcha` `3.8.0 -> 3.9.0`; (3) `rustls` `0.23.49` (`SECP384R1` classical fallback) deferred post-benchmark due to explicit handshake perf cost; (4) `vendor/wreq-util` & `egress_relay/terminate.rs` already send `X25519MLKEM768` (compatible with Cloudflare's `12-11` `cf.tls_client_key_exchange_group`), while `#1624` (ML-DSA / `0x12e0` / `0xca34`) remains deferred to M7 pending crates.io `btls 0.6.0` / `wreq 0.17.0` / `wreq-util 0.2.2`. | [Domain 01](01-standards-bot-auth-governance.md), [Domain 02](02-network-tls-quic-http-fingerprinting.md), [Domain 07](07-antibot-vendors-waf-challenges.md), [Domain 08](08-counter-techniques-tooling-solvers.md) |
| **In-Flight (Overlord Batch 1–2)** | `spec/4615` (PR `#4971`), `spec/4614` (`slot-23`) | Already built in Overlord's active branches: `spec/4615` PR `#4971` (DataDome full-header egress hygiene, `https://` proxy relay parity, Oxylabs `sticky_ip_lock`, Review+Disprove CLEAR in Batch 1) and `spec/4614` (`block_detection/rules.rs`, `human_input.rs` micro-behavior, `identity-profile` `form_factors`/WebGPU/ISA, ADR `0035`, 6/7 tickets committed). | [Domain 03](03-browser-fingerprinting-consistency.md), [Domain 05](05-behavioral-biometrics-deception.md), [Domain 06](06-ip-reputation-proxy-infrastructure.md), [Domain 07](07-antibot-vendors-waf-challenges.md) |
| **P2 — Watchlist** | Supply chain, WAFs, standards, engines | Watch Alarum/NetNut Tel Aviv §198A hearing (`2026-12-14`–`15`) & AGM (`2026-12-30`), AWS WAF `AWSManagedRulesAPISecurityRuleSet v1.0` (`2026-12-08`), IETF `draft-altanai-aipref-realtime-protocol-bindings` (`2026-12-12`), V8 inspector commits (`53f969a4`/`66312e3a`, `12-09`/`11`), and Camoufox `v159.0-beta.46` (`12-13`). | [CHANGELOG](CHANGELOG.md), [SOURCES](SOURCES.md) |
| **Resolved (`8422b1fd` -> `3b5471df`)** | `wording.toml`, `proving-ground/`, `request_signing.rs`, `use_signals.rs`, `client_hello.rs`, `deploy.sh` | Landed on `main`: ADR 0150 `wording.toml` expansion (`c2673ca1d4`) & Cloud cookie-replay boundary (`0b4dd73976`, `d9b38ca0bc`); reCAPTCHA `CreateAssessment` & AWS WAF positive label fix (`eb6186f1fe`, `f38b953477`); `cdp-probe.js`/`bot-probe.js` repairs (`48f8b87450`) & `versions.rs` `AS_OF = 2026-12-08` (`3fd458793f`); FoxIO BSD-3 JA4 `client_hello.rs` (`13c433d0a1`); `web-bot-auth 0.8.0` dual wire profiles (`c6cc9df985`, `3a02ad717f`), `aipref-vocab-08` (`4d46573ce0`, `17f6890ad7`), `x402` v2 (`59ed2e3b9a`, `e3160f30b6`), HTTP `402` blocks (`86a7afce26`), and Rung 1/2 deploy pins (`c3c4ca3be7`: `ANUBIS_VERSION=1.29.0`, `CLOUDFLARED_VERSION=2026.12.0`, `botid@1.5.14`, `@cap.js/widget@0.1.65`). | [CHANGELOG](CHANGELOG.md) |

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
| Live monitoring feeds, OSS repos, browser/crate JSON APIs, X/Bluesky/Mastodon accounts, subreddits/Discord/newsletters, academic venues, legal dockets, calendar triggers, `/antibot-watch` refresh loop & watch freshness history | [SOURCES](SOURCES.md), [CHANGELOG](CHANGELOG.md), [`/antibot-watch`](../../../../.agents/skills/antibot-watch/SKILL.md) |
