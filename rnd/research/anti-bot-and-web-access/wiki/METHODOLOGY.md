# Methodology, Cross-Audit Scorecard & Reusable Master Prompt

[← Wiki Index](README.md) | [Live Sources](SOURCES.md) | [Changelog](CHANGELOG.md) | [Glossary →](GLOSSARY.md)

---

## 1. Dual-Model Blind Research & Adversarial Reconciliation Protocol

To eliminate single-model blind spots, stale October 2026 assumptions, and unverified secondary claims, this Wiki was constructed on **`2026-12-08`** via a five-stage blind pipeline:

```mermaid
flowchart LR
    Charter["Stage 1: MECE 9-Domain Taxonomy & Master Prompt"] --> ArmA["Stage 2A (Blind): 9x Gemini 4 Neon XHigh (Exa, Context7, search_web, APIs, git)"]
    Charter --> ArmB["Stage 2B (Blind): 9x GPT-6.2 Astra XHigh (isolated read-only codex exec + live web_search)"]
    ArmA --> Synth["Stage 3: 9x Dedicated Cross-Audit Editors (live-verify every conflict & unique finding)"]
    ArmB --> Synth
    Synth --> Hub["Stage 4: Coordinator Link/Syntax Audit, Master Index, Glossary & Repo Drift Register"]
    Hub --> Sources["Stage 5: Prior-Research Consolidation + 5x Source-Intelligence Swarm (SOURCES.md & /antibot-watch)"]
```

### Isolation Guarantees
- **Identical Charters:** Both arms received the exact same 9 domain charters, date anchor (`2026-12-08`), epistemic labeling standard (`verified primary`, `*(self-reported)*`, `*(inferred)*`, `*(secondary)*`), and required 8-section output structure.
- **Zero Cross-Contamination:** Arm A wrote exclusively to an isolated Neon scratch directory and was forbidden from reading Arm B's directory. Arm B ran in ephemeral `-s read-only` `codex exec` sandboxes writing exclusively via `-o` to an isolated Astra scratch directory with zero access to Arm A's files or swarm board.
- **Adversarial Live Verification:** Each of the 9 dedicated Synthesis & Cross-Audit Editors read **both** full blind chapters (zero truncation), identified every disagreement or single-arm claim, live-checked the disputed primary source (RFCs, IETF Datatracker, Chromium/V8 git commits, GitHub releases/LICENSE files, SEC EDGAR 6-Ks, CourtListener/S.D.N.Y./N.D. Cal. dockets, academic papers, vendor changelogs), resolved conflicts decisively, and recorded every resolution in each chapter's `Dual-Model Cross-Audit & Reconciliation Log`.
- **Stage 5 Consolidation & Live Source-Intelligence Sweep:** After Stage 4, a coordinator pass reconciled 10+ cross-chapter drifts, folded every surviving empirical/legal detail from prior Goodfetch anti-bot research (`origin/research/stealth-state-of-the-art`, `paywall-consent-circumvention`, `cookie-reset-legal`, `common-pitfalls §4A`, Oct 8 lab TLS/identity reports, and solver cost benchmarks) into Chapters `01`–`09` before backing up and retiring the 3 superseded branches, and ran a 5-worker live-verified source-intelligence swarm (`src-oss-repos`, `src-vendors-standards`, `src-social-x`, `src-communities-academic`, `src-legal-dockets-nx`) to produce [SOURCES.md](SOURCES.md) (**991 live-verified URLs**) and the manual [`/antibot-watch`](../../../../.agents/skills/antibot-watch/SKILL.md) refresh skill.

---

## 2. Cross-Audit Reconciliation Scorecard (`2026-12-08`)

| Domain | Arm A (Neon XHigh) | Arm B (Astra 6.2 XHigh) | Canonical Chapter | Unique Verified URLs | Conflicts Live-Resolved | Notable Discrepancy / Catch Resolved Live |
|---|---:|---:|---:|---:|---:|---|
| **[01 Standards & Bot Auth](01-standards-bot-auth-governance.md)** | 94 KB (581 L) | 90 KB | 119 KB (624 L) | 121 | 9 | Proved via Datatracker API that Privacy Pass `arc-protocol-01`/`arc-crypto-01` expired (`Dead WG Document`) while `batched-tokens-10` entered IESG Evaluation (`2026-12-03`); verified Google Dec 4 `5xx`/`429` no-cache crawl halt & x402 LF transfer (`2026-04-02`). |
| **[02 Network, TLS/QUIC & H2–3](02-network-tls-quic-http-fingerprinting.md)** | 89 KB (649 L) | 73 KB | 112 KB (661 L) | 104 | 9 | Reconciled Dec 8 Chrome platform split (Win `159.0.8154.59` vs. Linux/CfT `158.0.8127.107`), FoxIO EP `4721364 A1`, BoringSSL `0x12e0` (`TLSEXT_TYPE_server_padding`), `btls@main`/`wreq-util@main` readiness for `#1624`, 3 `client_hello.rs` JA4 spec defects, and Goodfetch's Oct 8 8-client lab JA4 matrix. |
| **[03 Browser Fingerprinting](03-browser-fingerprinting-consistency.md)** | 113 KB (557 L) | 85 KB | 133 KB (610 L) | 115 | 10 | Caught *FP-Inconsistent* abstract-vs-Table-5 transposition (Table 5 proves `44.56%` DataDome / `52.93%` BotD evasion), verified Chrome 147 `32 GiB` `deviceMemory` cap, Firefox `145`→`147` Apple Silicon WebGPU, `bot-probe.js` null-WebGL silent pass, and `identity.rs` hardcoded `form_factors: None`. |
| **[04 Automation & CDP Leaks](04-automation-protocols-cdp-leaks.md)** | 95 KB (537 L) | 77 KB | 103 KB (528 L) | 99 | 8 | Overturned stale CDP `screenX===clientX` claim (patched in Chromium `4a0b96d3`, `2025-09-15`), mapped all 9 V8 inspector patches of 2026 (including `ede68f0c6b` Sveba fix `2026-07-10` & open `getErrorProperty`), confirmed `cdp-probe.js` false negatives on Chrome 156. |
| **[05 Behavioral & Deception](05-behavioral-biometrics-deception.md)** | 93 KB (501 L) | 70 KB | 124 KB (532 L) | 104 | 11 | Corrected Teoh et al. USENIX '25 (*Halligan* is the solver name, not author), verified DataDome Device Check non-behavioral doc wording, Cloudflare Precursor Monitor/Partitioned `__cf_bm`, Anubis `v1.29.0-pre1` `simd128` + `Ed25519` default, Cap `Apache-2.0`, GoAway `v0.7.0`, `A1`–`A13` operational failure modes, and 7 Goodfetch `human_input` gaps. |
| **[06 IP & Proxy Infrastructure](06-ip-reputation-proxy-infrastructure.md)** | 85 KB (486 L) | 82 KB | 107 KB (526 L) | 141 | 13 | Reconciled *Beyond RTT* (NDSS '26, 99%→8% recall), *Exit Signs* (Dec '26, <=64.4% feed overlap), Chrome IP Protection phaseout (`2026-11-20`), MaxMind P2P exclusion & shared-IPv4 updates, Alarum SEC 6-K CEO exit (`2026-11-24`), and `proxy/relay.rs` vs `egress_relay.rs` `https://` asymmetry. |
| **[07 Vendors & WAF Challenges](07-antibot-vendors-waf-challenges.md)** | 112 KB (564 L) | 83 KB | 130 KB (551 L) | 142 | 11 | Uncovered **AWS Bot Control `v7.0` (`10-21`) & `v8.0`/`LATEST` (`11-17`)** missed by both blind arms, Google verbatim `SiteVerify` `0.9` fail-open vs. `CreateAssessment` `429`, Cap Apache-2.0 license, Fastly AI Firewall scope, OSS block-detection rule seeds, and two Goodfetch `online.rs` oracle bugs. |
| **[08 Counter-Techniques & Solvers](08-counter-techniques-tooling-solvers.md)** | 119 KB (540 L) | 83 KB | 142 KB (588 L) | 161 | 13 | Verified commercial antidetect ledgers (Kameleo 159 `12-07`; Dolphin Anty `158` refuting `~144`), `tls-client` `v1.18.1` BSD-4→BSD-3 shift, `got-scraping` EOL, `thermoptic` ISC, `Ovobrowser` docs-only MIT (no C++ source), AIMultiple/HasData solver benchmarks, and *Reddit* docket `1:25-cv-08736` vs filename typo `25cv8763`. |
| **[09 Measurement & Legal Risk](09-measurement-benchmarking-legal-governance.md)** | 105 KB (456 L) | 96 KB | 158 KB (630 L) | 135 | 12 | Verified S.D.N.Y. ECF 204 (`2026-12-02` Oxylabs MTD) firing ADR 0150's trigger, *Amazon v. Perplexity* ECF 142 (`2026-11-30`), *Google* ECF 64 (SAC due `12-10`), `Cursory` dual `LGPL-3.0-or-later OR GPL-3.0-or-later`, `Selenium-Driverless` Git MIT vs PyPI `1.9.4` modified `CC BY-NC-SA 4.0`, EU/FR/DE/US paywall & cookie-reset authority, and 15-question counsel checklist. |
| **[SOURCES Directory](SOURCES.md)** | — | — | 272 KB (930 L) | 991 | — | 5-worker live-verified source-intelligence swarm: 80+ OSS repos, 65+ vendor/standards feeds, 47 researchers + 35 org handles, 14 subreddits/communities/academic venues, 13 U.S. dockets + EU/SEC/FTC/patent APIs, Do-Not-Poll traps, and `2026-12-08`–`2027-03-22` calendar. |
| **Total (9 Chapters + SOURCES)** | **936 KB** | **753 KB** | **1,400 KB (6,180 L)** | **1,887 unique** | **96** | **18/18 blind workers + 9/9 cross-audits + 5/5 source-intel workers succeeded; 0 broken links.** |

---

## 3. Reusable Master Prompt & Domain Charters

Use the prompt below to refresh this Wiki in a future blind dual-model swarm run (update the date anchor and repository baseline paths as needed).

### Master Research Mandate

```markdown
# Master Research Mandate: Exhaustive Anti-Bot & Web-Access Reference Wiki

**Date anchor:** <YYYY-MM-DD>. Every version number, release date, browser Stable channel (Chrome/Firefox/Safari), IETF draft revision, vendor product capability, license text, benchmark figure, and legal docket status MUST be verified live as of the date anchor. Never copy older snapshot numbers without re-verifying against live primary sources.

## Strict Methodology & Epistemic Rules
1. **Primary sources first:** Trace every claim to RFCs, IETF Datatracker drafts, W3C specs, browser source code/commits/blogs (Chromium/V8/Mozilla/WebKit), official vendor engineering docs/changelogs, peer-reviewed papers (ACM CCS, IMC, USENIX Security, NDSS, IEEE S&P, NeurIPS), GitHub releases/LICENSE files, SEC EDGAR filings, and court dockets/opinions.
2. **Audit existing baseline:** Explicitly contrast findings against the prior Wiki/ADR/codebase baseline — what still holds, what drifted, what was missing, and what errors are now resolved.
3. **Label evidence quality rigorously:**
   - Verified primary-source facts: inline `[Source Title (YYYY-MM-DD)](https://example.org/primary-source)`.
   - Vendor marketing or README claims: tag `*(self-reported)*`.
   - Inferences or secondary-only claims: tag `*(inferred)*` or `*(secondary)*`.
   - Unreachable pages (403/paywall/timeout) or unresolved questions: log explicitly in Section 8 — NEVER fabricate URLs, versions, commit SHAs, or statistics.
4. **Architecture & capability level only (Responsible Research):** Deep engineering analysis of detection vectors, protocols, wire formats, browser internals, standards, counter-technique architectures, defensive trade-offs, and test methodologies. No weaponized exploit scripts; never run live evasion probes against third-party websites.
5. **Blindness & Authorship:** Write strictly in English with zero AI author/co-author/generated-by lines. Each blind model arm writes only to its own isolated output path without reading the peer arm's files.

## Required Chapter Structure
1. `# Domain XX: <Title>` (Executive Summary, Core Mental Model, Late-Cycle Paradigm Shifts)
2. `## 1. Taxonomy, Architecture & Standards` (with valid Mermaid diagrams)
3. `## 2. Deep Technical Mechanics`
4. `## 3. State of the Art & Latest Developments`
5. `## 4. Comparative Reference Matrices`
6. `## 5. Defense vs. Automation Engineering Trade-offs & Repo Alignment`
7. `## 6. Reassessment of Prior Research & Codebase Audit`
8. `## 7. Verified Primary Sources & Bibliography`
9. `## 8. Unverified Claims, Conflicting Evidence & Open Research Questions`
```

### Nine MECE Domain Charters

1. **Domain 01 — Web Standards, Bot Authentication & Access Governance:** `robots.txt` (RFC 9309), IETF `aipref`, Cloudflare `Content-Signal` / `content-use`, W3C TDMRep, `X-Robots-Tag`, `llms.txt`; IETF Web Bot Auth (`draft-ietf-webbotauth-*`, RFC 9421, JWKS directory); Verified Bot & Signed Agent programs; Privacy Pass (RFC 9576–9578), PAT, PST; HTTP 402, Cloudflare Pay-Per-Crawl, x402, RSL, TollBit, Skyfire.
2. **Domain 02 — Network, TCP, TLS/QUIC & HTTP/2–3 Fingerprinting:** `p0f`, JA4T/JA4TS/JA4L, MTU/TTL/RTT proxy/tunnel detection; JA3→JA4/JA4S, GREASE, resumption `ja4_base`, PQ key shares (`X25519MLKEM768`), ML-DSA, ECH, ALPS, `trust_anchors`, `0x12e0`, cert compression; QUIC/HTTP/3 transport parameters & QPACK; Akamai HTTP/2 (`SETTINGS`, `WINDOW_UPDATE`, RFC 9218 `Priority`, pseudo-header order, HPACK); JA4H, Fetch Metadata, Client Hints; TLS stacks (`BoringSSL`/`btls`/`boring`/`rustls`/`NSS`/`OpenSSL`/`uTLS`); Cloudflare Signals Intelligence & FoxIO JA4+ licensing.
3. **Domain 03 — Browser Engine Internals, Client-Side Fingerprinting & Cross-Layer Consistency:** Navigator/Client Hints, Canvas 2D, WebGL/WebGL2/WebGPU, SwiftShader removal, AudioContext, Fonts & `ClientRects`, Codecs/EME/WebCodecs, WebRTC ICE/STUN, Permissions; V8 vs SpiderMonkey vs JSC quirks & prototype/native-code traps; Window vs OOPIF vs Dedicated/Shared/Service Worker parity; *FP-Inconsistent*, ACM CCS 2026, population-share realism, benign instability; Headless vs Headful deltas; CreepJS, BotD, FingerprintJS, brotector.
4. **Domain 04 — Automation Protocols, Driver Surfaces & Browser Isolation:** WebDriver `navigator.webdriver`/`cdc_*`; CDP `Runtime.enable`/`Console.enable` & V8 inspector leak timeline (2024–2026 patches), isolated worlds, `addScriptToEvaluateOnNewDocument` vs route timing, `sourceURL`, `Input.dispatch*` fidelity, `--remote-debugging-pipe`; W3C WebDriver BiDi, Firefox Juggler, WebKit Inspector; launch switches, quiet-browser hygiene (`X-Client-Data` variations seed), closed shadow roots, OOPIFs, Service Workers.
5. **Domain 05 — Behavioral Biometrics, Session Dynamics & Active Deception:** Pointer kinematics (velocity, acceleration, jerk, Fitts's Law, micro-tremors, exact-center click tells), touch/mobile sensors, keyboard dwell/flight/digraph/IME cadence, scroll/focus telemetry; per-site session ML (Cloudflare Precursor, Akamai Content Protector, DataDome, Castle), request graph & asset completeness, session warming; honeypot links vs revealable UI, AI tarpits (Cloudflare AI Labyrinth, Nepenthes, Iocaine, Quixotic), PoW tarpits (Anubis, GoAway), deceptive `200 OK` / soft-404 poisoning.
6. **Domain 06 — IP Reputation, Proxy Infrastructure & Network Trust:** Datacenter, ISP, Rotating Residential, Mobile CGNAT, IPv6 prefix reputation; Spur/IPQS/MaxMind/IPinfo/Scamalytics, Cloudflare residential-proxy ML, *Beyond RTT* (NDSS '26), *Exit Signs* (Dec '26), geo/timezone/WebRTC/DNS alignment; sticky session formats & lifetime limits, SOCKS5h/DNS/WebRTC/Happy Eyeballs leak prevention, MASQUE/`Proxy-Status`; 2026 proxy takedowns (IPIDEA, NetNut/Popa, Alarum SEC 6-Ks, SocksEscort/AVrecon), KYC/sourcing audits, pricing & markups.
7. **Domain 07 — Commercial Anti-Bot Vendors, WAFs & Challenge Architectures:** Architectural dossiers of Cloudflare, Akamai, DataDome, HUMAN (PerimeterX), Kasada & Vercel BotID, AWS WAF Bot Control, Google reCAPTCHA / Cloud Fraud Defense, hCaptcha, Imperva (Thales), F5/Shape, Arkose Labs, GeeTest, Castle, Fingerprint.com, Fastly, DDoS-Guard, Queue-it; open-source PoW & WAFs (Anubis, ALTCHA, Cap, GoAway, Cerberus, BunkerWeb, CrowdSec).
8. **Domain 08 — Counter-Techniques, Engine Patching, Solvers & Client Tooling:** Gen 1–4 taxonomy (JS patches → leak-free CDP drivers → C++ engine-patched browsers → next-gen engines); verified release/lag/license matrices (Camoufox, CloakBrowser, BotBrowser, fingerprint-chromium, Clearcote, Ovobrowser, commercial antidetect cores; Patchright, rebrowser-patches, nodriver, zendriver, pydoll, SeleniumBase, Botasaurus, DrissionPage, Scrapling, Lightpanda, Obscura); HTTP impersonation (`wreq`/`btls`, `curl-impersonate`/`curl_cffi`, `impit`, `tls-client`/`uTLS`, `primp`, `thermoptic`); Bayesian generators (`fingerprint-suite`, `fpgen`, `BrowserForge`) & humanizers (`Cursory`, `ghost-cursor`, Boğaziçi); escalation ladders, token/sensor markets (CapSolver, 2Captcha, CapMonster, NopeCHA, Hyper Solutions), VLM CAPTCHA benchmarks, commercial unblockers.
9. **Domain 09 — Measurement, Benchmarking, Licensing & Legal/Governance Boundaries:** Why naive probe sites & `200 OK` fail; 3-rung measurement ladder & content-verified zero-false-success oracles; audit of public benchmarks (Scrapeway, Proxyway, Browser Use, BrowserBench, FP-Inconsistent, Open CaptchaWorld, ARES); licensing & patent traps (FoxIO JA4 vs JA4+ License 1.1, CloakBrowser v1.3, BotBrowser Disclaimer, AGPL/SSPL/LGPL/MPL); US/EU/FR legal desk research (DMCA §1201 *Reddit v. SerpApi*, *Google v. SerpApi*, CFAA *Amazon v. Perplexity*, InfoSoc/DSM/CJEU *Anne Frank Fonds*, GDPR/CNIL/EDPB/AI Act, France CPI L.335-3-1 & CP 323-3-1, wording/marketing prong, paywall/cookie-reset boundaries, OSS vs Private vs Cloud placement).
