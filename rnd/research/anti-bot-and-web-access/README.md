# Anti-Bot Detection, Bot Management & Web Access

> **Status:** R&D reference material (`rnd/` — informs engineering and ADR reassessment; sets no product policy and provides no legal advice).
> **Latest refresh:** `2026-12-08` · **Refresh skill:** [`/antibot-watch`](../../../.agents/skills/antibot-watch/SKILL.md) ([`poll-fast.sh`](../../../.agents/skills/antibot-watch/scripts/poll-fast.sh))

This domain collects Goodfetch's consolidated research on web-access governance, transport and browser fingerprinting, automation-protocol surfaces, behavioral biometrics, proxy infrastructure, commercial WAFs and proof-of-work challenges, counter-techniques, measurement methodology, licensing, and legal boundaries.

## Contents

| Entry | Date | Scope |
| --- | --- | --- |
| **[Anti-Bot Reference Wiki](wiki/README.md)** (`wiki/`, 14 files) | 2026-12-08 | Nine-domain reference wiki (6,526 lines, 1,889 verified primary URLs, 26 Mermaid diagrams) plus live monitoring [sources directory](wiki/SOURCES.md), per-domain [freshness changelog](wiki/CHANGELOG.md), [methodology](wiki/METHODOLOGY.md), and [technical glossary](wiki/GLOSSARY.md). |
| **[Anti-Bot Upgrade Edges](2026-12-08-anti-bot-upgrade-edges.md)** | 2026-12-08 | Primary-source verification for Map `#4582` / Research `#4588`: `btls`/`wreq`/`wreq-util` upstream packaging (`#1624`, `#1175`), Rust `x402` v2 crate evaluation (`#780`, [ADR 0045](../../../docs/adr/0045-payment-required-is-a-block-cause-and-paid-fetches-are-opt-in.md)), and `challenges.goodfetch.dev` host capacity & BunkerWeb sizing. |

## Wiki Chapters (`wiki/`)

| Chapter | Topic |
| --- | --- |
| [01 — Web Standards, Bot Auth & Governance](wiki/01-standards-bot-auth-governance.md) | RFC 9309, RFC 9421 Web Bot Auth, IETF `aipref`, `Content-Signal`, Privacy Pass, x402, Pay-Per-Crawl |
| [02 — Network, TCP, TLS/QUIC & HTTP/2–3 Fingerprinting](wiki/02-network-tls-quic-http-fingerprinting.md) | JA4/JA4T/JA4H/JA4L, GREASE, `X25519MLKEM768`, ALPS, ECH, `0x12e0`, `0xca34`, HTTP/2 `SETTINGS`, HTTP/3 QUIC, `btls` vs `rustls` |
| [03 — Browser Engine Internals & Consistency](wiki/03-browser-fingerprinting-consistency.md) | Canvas, WebGL/WebGPU, SwiftShader removal, Audio, Fonts, Codecs, Workers/OOPIF parity, *FP-Inconsistent*, CreepJS/BotD |
| [04 — Automation Protocols & Driver Surfaces](wiki/04-automation-protocols-cdp-leaks.md) | `navigator.webdriver`, CDP `Runtime.enable` & 2026 V8 inspector leaks, WebDriver BiDi, Juggler, launch hygiene |
| [05 — Behavioral Biometrics & Active Deception](wiki/05-behavioral-biometrics-deception.md) | Mouse/keyboard kinematics, Cloudflare Precursor, session ML, honeypots, AI Labyrinth, Nepenthes, Iocaine, Anubis |
| [06 — IP Reputation & Proxy Infrastructure](wiki/06-ip-reputation-proxy-infrastructure.md) | Residential/ISP/mobile IPs, Spur, *Beyond RTT*, *Exit Signs*, sticky sessions, DNS/WebRTC leaks, proxy supply chains |
| [07 — Commercial WAFs & Challenge Architectures](wiki/07-antibot-vendors-waf-challenges.md) | Cloudflare, Akamai, DataDome, HUMAN, Kasada/BotID, AWS WAF, reCAPTCHA, hCaptcha, Imperva, F5/Shape, Arkose, Anubis/ALTCHA/Cap |
| [08 — Counter-Techniques, Tooling & Solvers](wiki/08-counter-techniques-tooling-solvers.md) | Gen 1–4 browser forks, TLS relays (`wreq`/`impit`/`curl_cffi`), filter lists, solvers, unblockers |
| [09 — Measurement, Licensing & Legal Boundaries](wiki/09-measurement-benchmarking-legal-governance.md) | Three-rung measurement ladder, benchmark audits, FoxIO JA4+ licensing, DMCA §1201, CFAA, EU/FR/DE paywall and cookie-reset law |
| [SOURCES](wiki/SOURCES.md) · [CHANGELOG](wiki/CHANGELOG.md) · [METHODOLOGY](wiki/METHODOLOGY.md) · [GLOSSARY](wiki/GLOSSARY.md) | Machine-pollable feeds, per-domain freshness tracker, dual-model audit protocol, and cross-domain glossary |

## Scope Boundary & Prior-Research Consolidation

Per [ADR 0150](../../../docs/adr/0150-the-token-service-and-sensor-data-adapters-join-the-private-component-the-wording-list-grows-and-the-framework-takes-no-solving-logic.md), the four retired October 2026 legal/stealth studies (`stealth-state-of-the-art`, `stealth-legal-exposure`, `cookie-reset-at-scale-legal`, `paywall-consent-circumvention-legal`) are excluded from `main`. Their public architectural and legal-boundary conclusions are consolidated in the [Anti-Bot Reference Wiki](wiki/README.md) (see especially [Domain 09](wiki/09-measurement-benchmarking-legal-governance.md)) and referenced by [ADR 0035](../../../docs/adr/0035-stealth-is-a-settable-catalog-led-by-a-goodfetch-built-chromium.md) and [ADR 0052](../../../docs/adr/0052-a-wall-allowance-lets-a-person-approve-reading-past-walls-by-generic-means.md).

## Related Watch Tooling

- Manual watch skill: [`.agents/skills/antibot-watch/SKILL.md`](../../../.agents/skills/antibot-watch/SKILL.md)
- Zero-auth feed & local-pin poller: [`.agents/skills/antibot-watch/scripts/poll-fast.sh`](../../../.agents/skills/antibot-watch/scripts/poll-fast.sh)
