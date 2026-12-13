[← Wiki Index](README.md) | [Domain 02 →](02-network-tls-quic-http-fingerprinting.md)

# Domain 01: Web Standards, Bot Authentication & Access Governance

> **Verification anchor:** `2026-12-13T14:27Z` (refreshed for `cloudflare/web-bot-auth 0.9.0` & `draft-altanai-aipref-realtime-protocol-bindings`). Deep-audited against live primary sources on **2026-12-08**; Goodfetch codebase audit refreshed through commit `3b5471df` (`2026-12-13`).
>
> **Evidence convention:** Primary-source facts carry inline dated citations (publication/revision date where available; `2026-12-08` for rolling manuals and live registries verified on the cutoff date). Vendor capability or compliance statements are tagged *(self-reported)*; secondary analyses are tagged *(secondary)*; architectural synthesis or implications are tagged *(inferred)*. Unverified or open items are isolated in Section 8.

## Executive Summary & Core Mental Model

Web access governance has transitioned from heuristic, binary bot filtering into a **four-plane control architecture** separating **crawl acquisition**, **post-fetch usage and licensing rights**, **cryptographic client authentication or anonymous attestation**, and **automated enforcement and settlement**. Historically, sites relied on voluntary text directives (`robots.txt`), trivially forged `User-Agent` strings, brittle static IP allowlists, and interactive CAPTCHAs. By December 2026, large-scale AI training/retrieval crawlers and user-directed autonomous browser agents drove standards bodies (IETF, W3C, Linux Foundation) and major edge networks (Cloudflare, AWS WAF, Akamai, DataDome, HUMAN Security, Fastly) to formalize deterministic, protocol-level governance primitives.

A single publisher can simultaneously allow a crawler to fetch an article, ask search engines to index it, reserve AI training rights, require a signed identity at the edge, and charge per request for commercial reuse. Each decision answers a distinct question and relies on distinct evidence:

| Governance Question | Appropriate Protocol Evidence | What Remains for Origin or Operator Policy |
|---|---|---|
| May this cooperative crawler fetch this URL now? | Applicable `robots.txt` (RFC 9309) group, path rule, cache state, and rate limit | Whether the origin actually serves the resource |
| May this fetched representation enter a search index, RAG pipeline, or training corpus? | Purpose-specific directives (`Content-Usage`, `__usage_ai-training`, `Content-Signal`, TDMRep, `X-Robots-Tag`, RSL 1.0) | Which downstream workflow runs and whether a bilateral contract supersedes generic preferences |
| Which automated operator signed this HTTP request? | Verified RFC 9421 signature, covered components, and key binding to a `Signature-Agent` URL | Whether that operator, delegated tenant, or specific action is authorized |
| Has this client satisfied an anonymous legitimacy check? | Valid Privacy Pass / PAT / PST token from a trusted issuer, redemption context, and double-spend check | What the issuer attests and what access friction to waive |
| May this agent purchase or commercially reuse this resource? | Principal spending authority, accepted HTTP `402` / OAuth offer, license scope, and confirmed settlement receipt | Whether reuse scope, duration, audience, and debited amount match terms |

Two structural invariants follow *(inferred)*: **authentication does not imply authorization**, and **preference signaling is not technical enforcement**. A cryptographically verified, paid request can still be declined by origin policy, while an HTTP `200 OK` response settles only transport delivery—not whether the payload is an HTML challenge, a search-only excerpt, or a commercially licensed asset ([RFC 9110 §§15.3, 15.5](https://www.rfc-editor.org/rfc/rfc9110)).

### Key Paradigm Shifts & Late-2025 to December 2026 Headlines

- **Web Bot Auth consolidated into a single IETF WG draft (`-01`), creating a live wire-format split with Cloudflare's edge:** Chartered `2025-10-23`, the IETF `webbotauth` Working Group folded the expired individual architecture and directory drafts (`draft-meunier-*-05`, expired `2026-09-03`) into **[`draft-ietf-webbotauth-httpsig-protocol-01`](https://datatracker.ietf.org/doc/draft-ietf-webbotauth-httpsig-protocol/)** (`2026-10-29`). While `-01` mandates RFC 9651 Structured Field Dictionary syntax for `Signature-Agent` (`sig1="https://..."`, covered via `"signature-agent";key="sig1"`), Cloudflare's live production verifier documentation (`2026-10-08`, verified `2026-12-08`) still implements `draft-meunier-web-bot-auth-architecture-02` / `draft-meunier-http-message-signatures-directory-03` (`sf-string` syntax `"https://..."`) and rejects the `;key=` component parameter. Cloudflare's Rust reference crate `web-bot-auth` reached **`0.8.0`** (`2026-11-10`), with `main` branch work targeting `-01`, `@query-param`, and post-quantum **ML-DSA-44** (FIPS 204).
- **Two shared AI-preference tracks now coexist alongside Cloudflare's expanded `Content-Signal`:** Inside IETF `aipref`, **`draft-ietf-aipref-vocab-08`** (`2026-09-14`) and **`draft-ietf-aipref-attach-05`** (`2026-08-19`) narrowed the vocabulary to strictly three tokens (`train-ai`, `ai-use`, `search`, dropping earlier `tdm`/`bulk`/`genai`) without yet achieving WG consensus. In parallel, an individual draft (**`draft-kelley-aipref-training-preference-signal-01`**, `2026-11-16`) proposed a shared `robots.txt` policy token (`User-agent: __usage_ai-training`), backed by coordinated `2026-10-30` announcements from Google, Microsoft (targeting `2027-02-01`), OpenAI, and Anthropic. Meanwhile, on `2026-11-02`, Cloudflare added a fourth non-boolean axis—**`content-use`** (`use=immediate|reference|full`)—to its managed `robots.txt` `Content-Signal` block.
- **Verified-bot identity now distinguishes Direct operators from multi-tenant Intermediaries:** Effective `2026-07-01` (Radar/BotBase updated `2026-11-09`–`12`), Cloudflare merged Signed Agents into Verified Bots with **`Direct`** vs. **`Intermediary`** classification and began experimenting with RFC 7239 `Forwarded: for="<operator>";use="<scope>"` for transitive trust. Multi-vendor RFC 9421 verification expanded across **AWS WAF Bot Control** (`Version_4.0` CloudFront -> `Version_6.0` Regional on `2026-06-01`, followed by `Version_7.0` token provenance on `2026-10-21` and `Version_8.0` / `LATEST` confidence levels on `2026-11-17`, paired with AWS Agent Registry `2026-11-20` and Bedrock AgentCore Browser), **Akamai**, **DataDome**, and **HUMAN Security**.
- **Privacy Pass `batched-tokens-10` reached IESG Evaluation while ARC expired; Chrome Private State Tokens survived the Privacy Sandbox rollback:** `draft-ietf-privacypass-batched-tokens-10` entered **IESG Evaluation** (`2026-12-03`), whereas `draft-ietf-privacypass-arc-protocol-01` and `arc-crypto-01` **expired** on `2026-09-03` (`Dead WG Document`) and three other WG extensions lapsed in mid-November 2026 awaiting chair/WGLC action. Conversely, Google's live Privacy Sandbox status (`2026-11-20`, verified `2026-12-08`) explicitly retains **Private State Tokens (PST)** under **"Continue to support"** despite deprecating and removing Topics, Protected Audience, Attribution Reporting, and Shared Storage.
- **HTTP `402` monetization transitioned from single-vendor beta to multi-rail open governance:** **RSL 1.0** (`RSL-SPEC-1.0`) shipped `2025-12-10`; **x402 v2** launched `2025-12-11` and transferred into the neutral **Linux Foundation x402 Foundation** (`x402-foundation/x402`) on `2026-04-02`, standardizing `PAYMENT-REQUIRED`/`PAYMENT-SIGNATURE`/`PAYMENT-RESPONSE` headers, CAIP-2 networks, four schemes (`exact`, `upto` over both EIP-3009 and Permit2, `batch-settlement` including `cloudflare:402`, and `auth-capture`), and `HTTP`/`MCP`/`A2A` bindings. Cloudflare now spans three commercial surfaces: **AI Crawl Control (GA) / Pay Per Crawl (private beta)**, **Monetization Gateway (US-only x402 closed beta)**, and **Pay Per Use (opt-in downstream licensing beta)**.

---

## 1. Taxonomy, Architecture & Standards

### 1.1 The Four-Plane Governance Architecture

Governance mechanisms operate at different stages of the HTTP lifecycle. Acquisition policy (`Plane 1`) is evaluated *before* fetching a target resource; cryptographic identity or anonymous attestation (`Plane 3`) is evaluated *at request arrival* by an edge WAF or origin; representation-level usage and licensing signals (`Plane 2`) may appear only *after* fetching headers or markup; and settlement rails (`Plane 4`) gate delivery or audit downstream commercial reuse.

```mermaid
flowchart TB
    subgraph P1["Plane 1: Acquisition and Indexing Preferences (Voluntary)"]
        R["robots.txt (RFC 9309) - Origin-scoped Allow/Disallow"]
        M["X-Robots-Tag and meta robots - Per-resource indexing"]
        L["llms.txt v2.1 and Link rel=alternate - Markdown discovery"]
    end

    subgraph P2["Plane 2: Post-Fetch AI Usage and Licensing Signals (Voluntary / Legal)"]
        AP["IETF aipref - Content-Usage (HTTP and robots.txt)"]
        SH["Shared Training Token - User-agent: __usage_ai-training"]
        CS["Cloudflare Content-Signal - search, ai-input, ai-train, use"]
        TD["W3C TDMRep - tdmrep.json, HTTP header, embedded meta"]
        RSL["RSL 1.0 XML - Machine-readable license terms"]
    end

    subgraph P3["Plane 3: Cryptographic Identity and Anonymous Attestation (Verifiable)"]
        WBA["IETF Web Bot Auth (RFC 9421) - Named cryptographic identity"]
        RDNS["Double-rDNS and Published CIDR JSON - Fleet network identity"]
        PP["Privacy Pass (RFC 9576-9578), Apple PAT, Chrome PST - Unlinkable attestation"]
    end

    subgraph P4["Plane 4: Edge Enforcement and Automated Settlement (Hard Gate)"]
        WAF["Edge WAF and Bot Management - Cloudflare, AWS, Akamai, DataDome, HUMAN, Fastly"]
        PPC["Cloudflare Pay Per Crawl - 402 + crawler-price + WBA"]
        X402["Linux Foundation x402 v2 - 402 + PAYMENT-SIGNATURE + Facilitator"]
        OLP["RSL OLP/CAP, TollBit (302), Skyfire KYAPay, CF Pay Per Use"]
    end

    P1 -->|"Declares crawl rules"| WAF
    P2 -->|"Declares legal/purpose bounds"| WAF
    WBA -->|"Authenticates bot/agent"| WAF
    RDNS -->|"Verifies infrastructure fleets"| WAF
    PP -->|"Suppresses interactive challenge"| WAF
    WAF -->|"Enforces allow, rate-limit, block, or 402"| PPC
    WAF -->|"Enforces allow, rate-limit, block, or 402"| X402
    WAF -->|"Enforces redirect or license token gate"| OLP
    WBA -.->|"Signs crawler-*-price commitment"| PPC
    WBA -.->|"Signs cloudflare:402 batch-settlement"| X402
```

### 1.2 Master Inventory of Standards & Specifications (Verified 2026-12-08)

| Standard / Protocol | Steward / Working Group | Canonical Identifier | Standing as of 2026-12-08 | Published / Updated | Primary Scope |
|---|---|---|---|---|---|
| **Robots Exclusion Protocol** | IETF | [RFC 9309](https://www.rfc-editor.org/rfc/rfc9309) | Proposed Standard RFC | 2022-09-09 | Origin-scoped crawl `Allow`/`Disallow` rules |
| **HTTP Semantics (`402`)** | IETF HTTPBIS | [RFC 9110](https://www.rfc-editor.org/rfc/rfc9110) | Internet Standard (STD 97) | 2022-06 | Core HTTP semantics; `402 Payment Required` (§15.5.3) |
| **Structured Field Values** | IETF HTTPBIS | [RFC 9651](https://www.rfc-editor.org/rfc/rfc9651) | Proposed Standard RFC (obsoletes RFC 8941) | 2024-09 | Typed HTTP Dictionaries, Lists, Items, Tokens, Byte Sequences |
| **HTTP Message Signatures** | IETF HTTPBIS | [RFC 9421](https://www.rfc-editor.org/rfc/rfc9421) | Proposed Standard RFC | 2024-02-14 | Detached HTTP component signing & `Accept-Signature` |
| **Digest Fields** | IETF HTTPBIS | [RFC 9530](https://www.rfc-editor.org/rfc/rfc9530) | Proposed Standard RFC | 2024-02 | `Content-Digest` / `Repr-Digest` payload integrity |
| **JWK Thumbprint & CFRG OKP** | IETF JOSE | [RFC 7638](https://www.rfc-editor.org/rfc/rfc7638) / [RFC 8037](https://www.rfc-editor.org/rfc/rfc8037) | Proposed Standard RFCs | 2015-09 / 2017-01 | Deterministic SHA-256 `kid` derivation (incl. Ed25519) |
| **AI Preferences Vocabulary** | IETF `aipref` WG | [`draft-ietf-aipref-vocab-08`](https://datatracker.ietf.org/doc/draft-ietf-aipref-vocab/) | Active WG Draft (explicitly no WG consensus) | 2026-09-14 (exp. 2027-03-18) | 3-token usage vocabulary (`train-ai`, `ai-use`, `search`) |
| **AI Preferences Attachment** | IETF `aipref` WG | [`draft-ietf-aipref-attach-05`](https://datatracker.ietf.org/doc/draft-ietf-aipref-attach/) | Active WG Draft | 2026-08-19 (exp. 2027-02-20) | `Content-Usage` HTTP header & `robots.txt` directive |
| **Shared Training Preference Signal** | Individual (`aipref` area) | [`draft-kelley-aipref-training-preference-signal-01`](https://datatracker.ietf.org/doc/draft-kelley-aipref-training-preference-signal/) | Active Individual Draft | 2026-11-16 (exp. 2027-05-20) | `User-agent: __usage_ai-training` in standard `robots.txt` |
| **Content Signals Policy** | Cloudflare (CC0) | [contentsignals.org](https://contentsignals.org/) | De facto vendor-deployed open policy | 2025-09-24 (`content-use` 2026-11-02) | `Content-Signal:` (`search`, `ai-input`, `ai-train`, `use`) |
| **TDM Reservation Protocol** | W3C TDMRep CG | [CG-FINAL-tdmrep-20240510](https://www.w3.org/community/reports/tdmrep/CG-FINAL-tdmrep-20240510/) | W3C Final Community Group Report (non-Rec) | 2024-05-10 (CG ReSpec active) | EU DSM Art. 4 opt-out (`tdmrep.json`, header, HTML/EPUB/PDF) |
| **`llms.txt`** | Answer.AI / Community | [llmstxt.org](https://llmstxt.org/) (v2.1) | Informal community proposal | Orig. 2024-09-03; v2.1 Nov 2026 | Markdown index & `Link` discovery for LLM agents |
| **Web Bot Auth Protocol** | IETF `webbotauth` WG | [`draft-ietf-webbotauth-httpsig-protocol-01`](https://datatracker.ietf.org/doc/draft-ietf-webbotauth-httpsig-protocol/) | Active WG Draft (Standards Track) | 2026-10-29 (exp. 2027-05-02) | RFC 9421 bot signing, `Signature-Agent`, JWKS discovery |
| **Privacy Pass Core Triad** | IETF `privacypass` WG | [RFC 9576](https://www.rfc-editor.org/rfc/rfc9576), [9577](https://www.rfc-editor.org/rfc/rfc9577), [9578](https://www.rfc-editor.org/rfc/rfc9578) | Informational (9576) + Proposed Standards (9577–9578) | 2024-06-13 | `PrivateToken` HTTP auth, VOPRF (`0x0001`), Blind RSA (`0x0002`) |
| **Privacy Pass Batched Tokens** | IETF `privacypass` WG | [`draft-ietf-privacypass-batched-tokens-10`](https://datatracker.ietf.org/doc/draft-ietf-privacypass-batched-tokens/) | Active — **IESG Evaluation** | 2026-12-03 (exp. 2027-05-06) | Multi-token batched issuance |
| **Privacy Pass ARC & Extensions** | IETF `privacypass` WG | [`arc-protocol-01`](https://datatracker.ietf.org/doc/draft-ietf-privacypass-arc-protocol/), [`public-metadata-03`](https://datatracker.ietf.org/doc/draft-ietf-privacypass-public-metadata-issuance/), [`expiration-00`](https://datatracker.ietf.org/doc/draft-ietf-privacypass-expiration-extension/) | **Expired** (`arc-*` Dead WG Doc; others lapsed Nov 2026 awaiting chair/WGLC) | Exp. 2026-09-03 / 2026-11-14–16 | Anonymous rate limits, public metadata, token expiration |
| **Private State Tokens (PST)** | W3C WICG / Chrome | [WICG/trust-token-api](https://github.com/WICG/trust-token-api) | Shipped in Chrome 115+; WICG CG spec | Chrome status confirmed 2026-11-20 | Browser-stored anti-fraud blind tokens |
| **x402 Payment Protocol** | Linux Foundation (`x402-foundation`) | [x402 Specification v2](https://github.com/x402-foundation/x402/blob/main/specs/x402-specification-v2.md) | Active open standard (Apache-2.0) | v2 2025-12-11; LF 2026-04-02; commits 2026-12-08 | HTTP/MCP/A2A `402` payments (`exact`, `upto`, `batch-settlement`, `auth-capture`) |
| **Really Simple Licensing** | RSL Collective | [RSL-SPEC-1.0](https://rslstandard.org/rsl) | Industry Recommendation | 2025-12-10 | XML AI licensing vocabulary + OLP (OAuth2) / CAP / EMS |

---

## 2. Deep Technical Mechanics

### 2.1 Crawler Acquisition, AI Preferences & Licensing Signals

#### 2.1.1 `robots.txt` (RFC 9309)

[RFC 9309 (2022-09-09)](https://www.rfc-editor.org/rfc/rfc9309) standardizes the Robots Exclusion Protocol (REP). Precision on normative strength (`MUST` vs. `SHOULD` vs. `MAY`) and operator divergences is essential for compliant parser engineering:

- **Origin Scoping & Retrieval (§2.1, §2.3):** Rules at `scheme://authority/robots.txt` govern *exclusively* that exact `(scheme, host, port)` tuple. `https://example.org/robots.txt` does not govern `http://example.org` or `https://sub.example.org`. The `/robots.txt` URI itself is implicitly allowed (§2.2.2).
- **Encoding, Fault Tolerance & Parsing Limit (§2.2, §2.3.1.5, §2.5):** Files are UTF-8 plain text (stripping an optional UTF-8 BOM), accepting `LF`, `CRLF`, and `CR` line endings and `#` comments. Crawlers MUST attempt to parse every line and apply parseable rules while ignoring malformed lines rather than discarding the file. Crawlers MUST support a parsing limit of at least **500 KiB** (`512,000` bytes; §2.5); bytes beyond the limit may be ignored. Unknown directives (`Sitemap:`, `Content-Signal:`, `License:`) do not terminate a `User-agent` group (§2.2.4).
- **Group Selection & Precedence (§2.2.1):** Product tokens (`[a-zA-Z_-]+`) are matched **case-insensitively** against `User-agent` lines. All groups matching the crawler's product token are **merged** into one effective rule set. The wildcard group `User-agent: *` applies *only* when no product-specific group matches—a specific group does not inherit wildcard restrictions.
- **Path Matching & Tie-Breaking (§2.2.2–§2.2.3):** Matching runs from the start of the request target (`path` + `?query`) over percent-encoded octets (decoding unreserved characters per RFC 3986 without decoding escaped reserved delimiters) and SHOULD be **case-sensitive**. `*` matches zero or more octets; a trailing `$` anchors end-of-target; literal `*` and `$` are matched via `%2A` and `%24`. **Longest match measured in octets of the rule pattern MUST win**—rule order does not decide. When an `Allow` rule and a `Disallow` rule are equivalent in length, RFC 9309 §2.2.2 states the **`Allow` rule SHOULD be used** (recommended, not `MUST`). If no rule matches (or a `Disallow:` value is empty), crawling is permitted under REP.

| `/robots.txt` Fetch Outcome | Normative RFC 9309 Consequence (§2.3–§2.4) | Key Google Divergence ([Manual, 2026-12-04](https://developers.google.com/crawling/docs/robots-txt/robots-txt-spec)) |
|---|---|---|
| **2xx (Success)** | Parse and obey valid rules. | Enforces 500 KiB cap; most-specific user-agent selection. |
| **3xx (Redirects, §2.3.1.2)** | Crawlers **SHOULD** follow at least **5 consecutive redirects** (including cross-authority). If a file is reached within 5 hops, it **MUST** be obeyed in the context of the *initial* authority. Past 5 hops, crawlers **MAY** treat the file as unavailable. | Follows up to 5 hops; unresolved redirect chains treated as unavailable (no restrictions). |
| **4xx (Unavailable, §2.3.1.3)** | Treat as unavailable (no REP restrictions; grants no license or credential). | Treats **HTTP `429 Too Many Requests`** as a server error (`5xx`-equivalent), *not* as `4xx` unavailable. |
| **5xx / Unreachable (§2.3.1.4)** | Crawlers **MUST** assume **complete disallow**. After a reasonably long period (example: 30 days), crawlers may treat as unavailable or use a cached copy. | Stops crawling for **12 hours**; then uses last cached copy for up to **30 days**. **Without a cached copy, Google stops crawling during that entire interval.** After ~30 days, general site availability determines whether Google treats it as unrestricted or keeps stopping. DNS/network failures are handled separately and generally halt crawling. |
| **Caching (§2.4)** | Standard HTTP caching applies; crawlers **SHOULD NOT** use cached copies longer than **24 hours**, except during `5xx`/unreachable fallback. | Respects standard HTTP cache headers up to ~24 hours. |

- **Non-Standard `Crawl-delay`:** Deliberately omitted from RFC 9309. **Google ignores `Crawl-delay`** completely; **Bing**, **Anthropic** (documented as supported where appropriate), **Common Crawl (`CCBot`)**, **Apache Nutch** (30 s default cap), **StormCrawler** (30 s), **Heritrix** (up to 300 s), and **Crawlee v4** honor it, whereas **Scrapy** does not out of the box. `Crawl-delay` has operator-specific semantics and cannot substitute for server-enforced rate limiting or HTTP `Retry-After`.

#### 2.1.2 Major AI Bot & Search User-Agent Tokens (Verified 2026-12-08)

Major AI and search operators now separate crawlers across three operational planes—**model training**, **search/citation indexing**, and **user-triggered live retrieval**—so sites can restrict training without forfeiting search discovery. Note that a single provider fetch can serve multiple permitted purposes (for example, OpenAI documents that one crawl may serve both training and search when both are allowed, and Google decouples Search generative features from Gemini training/grounding):

- **OpenAI ([crawler catalogue, verified 2026-12-08](https://developers.openai.com/api/docs/bots)):** `GPTBot` (training; [`openai.com/gptbot.json`](https://openai.com/gptbot.json)), `OAI-SearchBot` (ChatGPT search indexing; [`openai.com/searchbot.json`](https://openai.com/searchbot.json)), `ChatGPT-User` (on-demand user fetches, which OpenAI notes may fall outside `robots.txt` rules; [`openai.com/chatgpt-user.json`](https://openai.com/chatgpt-user.json)), and `OAI-AdsBot` (ad landing page review; `openai.com/adsbot.json`).
- **Anthropic ([crawler controls, verified 2026-12-08](https://support.claude.com/en/articles/8896518-does-anthropic-crawl-data-from-the-web-and-how-can-site-owners-block-the-crawler)):** `ClaudeBot` (training), `Claude-SearchBot` (search indexing), and `Claude-User` (user-triggered retrieval). Notably—unlike OpenAI (`ChatGPT-User`) and Perplexity (`Perplexity-User`)—Anthropic explicitly documents a publisher's ability to disallow `Claude-User` in `robots.txt`, honors `Crawl-delay`, and publishes a consolidated CIDR JSON feed at [`claude.com/crawling/bots.json`](https://claude.com/crawling/bots.json).
- **Google ([gen-AI controls, 2026-11-24](https://developers.google.com/search/docs/fundamentals/gen-ai-controls); [verification, 2026-11-23](https://developers.google.com/crawling/docs/crawlers-fetchers/verify-google-requests)):** `Googlebot` (Search indexing), `Google-Extended` (usage-control token—not a separate crawler—opting out of Gemini training and Vertex AI/Gemini grounding without affecting Search ranking), and `GoogleOther` (generic R&D fetching). Separate from `Google-Extended`, Google rolled out a **Search Console control** for generative features within Search worldwide by **2026-08-31** ([Search Console Help](https://support.google.com/webmasters/answer/16908024)). Official IP feeds split into `common-crawlers.json`, `special-crawlers.json`, and `user-triggered-fetchers.json`.
- **Microsoft ([publisher controls, 2026-10-30](https://blogs.bing.com/search/2026/10/your-content-your-choice-clearer-preferences-for-training-and-grounding/)):** `Bingbot` (Search & Copilot index; double-rDNS `*.search.msn.com` + [`bingbot.json`](https://www.bing.com/toolbox/bingbot.json), honors `Crawl-delay`), plus announced page-level `ai-training:disallow`, `ai-grounding:disallow`, and `DisallowExtended` controls targeting **2027-02-01**.
- **Apple ([About Applebot, 2026-09-04](https://support.apple.com/en-us/119829)):** `Applebot` (Siri/Spotlight search) and `Applebot-Extended` (control token opting out of Apple Intelligence model training while preserving search eligibility; Apple separately honors `nosnippet` and paywall metadata for generative context).
- **Perplexity ([crawler catalogue, verified 2026-12-08](https://www.perplexity.ai/docs/resources/perplexity-crawlers)):** `PerplexityBot` (search indexing/citations; disclaims foundation-model training *(self-reported)*) and `Perplexity-User` (on-demand user fetches; generally ignores `robots.txt` per operator policy), each with published IP feeds.
- **Common Crawl ([`CCBot`, verified 2026-12-08](https://commoncrawl.org/ccbot)):** Open web archive corpus widely ingested for third-party LLM training. Honors RFC 9309 (including 5 redirects) and `Crawl-delay`; publishes IPv4/IPv6 ranges (documenting rDNS support for IPv4 and a limitation for IPv6) and operates a separate **Opt-Out Ledger** (`2025-09-17`) to communicate legal exclusion requests downstream.
- **Meta, Amazon & ByteDance:** `Meta-ExternalAgent` (AI training/indexing), `meta-webindexer`, `meta-externalfetcher`; `Amazonbot`; `Bytespider`.

#### 2.1.3 IETF AI Preferences (`aipref`) & The Shared Training Preference Signal

Two complementary preference specifications are active in the IETF ecosystem as of December 2026—neither is an RFC yet:

1. **IETF `aipref` Working Group Drafts (Chartered `2025-03-19`):**
   - **[`draft-ietf-aipref-vocab-08` (2026-09-14)](https://datatracker.ietf.org/doc/draft-ietf-aipref-vocab/)** (*A Vocabulary For Expressing AI Usage Preferences*, P. Keller & M. Thomson; carries an explicit `"DO NOT REFLECT CONSENSUS"` banner):
     - **Three-State Data Model (§3, §5):** Every usage category evaluates to **`allowed`**, **`disallowed`**, or **`unknown`** (absent statements yield `unknown`, with no universal default).
     - **Exact 3-Category Core Vocabulary (§4, §6.1):** Earlier hierarchical tokens (`tdm`, `ai`, `genai`, and Goodfetch's legacy `bulk`) are **absent** from `-08`. Only three **case-sensitive** tokens exist:
       - `train-ai` (§4.1): Modifying learned parameters of a **generative AI model** (explicitly excludes exclusively non-generative ranking/classification/scoring models).
       - `ai-use` (§4.2): Supplying an asset as input to a generative AI model when the asset is **not directly provided by the user** (excludes `train-ai`; Open Issue #249 remains open on whether user-supplied URLs count as direct supply).
       - `search` (§4.3): Directing users to original assets via direct links and relevance-oriented excerpts (explicitly **excludes** generated summaries; includes accessibility transformations such as translation/TTS). Crucially, **`search=y` permits internal model training/use strictly when the model and its outputs are used exclusively for that search application**.
     - **Conflict Resolution & Serialization (§5–§6):** Combining multiple statements applies **most-restrictive-wins** per category (`disallowed` > `allowed` > `unknown`), while explicit contractual agreements supersede machine-readable preferences (§5.2). Serialization uses an **RFC 9651 Structured Fields Dictionary** with single-byte Token values `y` and `n`:
       ```http
       Content-Usage: train-ai=n, ai-use=n, search=y
       ```
       Per RFC 9651 §4.2.2, duplicate keys resolve to the **last** occurrence; non-Token values (bare boolean keys `train-ai` or quoted strings `search="n"`) yield `unknown`; **uppercase keys fail Dictionary parsing entirely** (making all preferences `unknown`). Unknown labels and parameters MUST be ignored (§6.4).
   - **[`draft-ietf-aipref-attach-05` (2026-08-19)](https://datatracker.ietf.org/doc/draft-ietf-aipref-attach/)** (*Associating AI Usage Preferences with Content in HTTP*, G. Illyes & M. Thomson):
     - Registers the `Content-Usage` HTTP response header (§2, no special HTTP cache semantics) and proposes updating RFC 9309 to add a `Content-Usage: [/path] <dictionary>` directive inside `robots.txt` `User-agent` groups (§3).
     - Establishes a **two-stage evaluation**: first apply `Allow`/`Disallow` for acquisition; for crawlable resources, match `Content-Usage` by longest-octet path specificity. Unlike `Allow`/`Disallow` ties (where `Allow` SHOULD win), **equal-path conflicting `Content-Usage` lines combine via `vocab` §5.1 (most restrictive wins)**. Updates to `robots.txt` are **not retroactive** to prior acquisitions (§3.3). At **IETF 127 (`2026-11-16`)**, the WG assigned follow-up work on REP parser compatibility and attachment mechanics ([IETF 127 AIPREF minutes](https://datatracker.ietf.org/doc/minutes-127-aipref/)).

2. **Shared AI Training Preference Signal (`User-agent: __usage_ai-training`):**
   - **[`draft-kelley-aipref-training-preference-signal-01` (2026-11-16)](https://datatracker.ietf.org/doc/draft-kelley-aipref-training-preference-signal/)** (K. Kelley, Anthropic; individual Internet-Draft) avoids new `robots.txt` directive names by reusing standard RFC 9309 grammar with a dedicated policy token (never sent in HTTP `User-Agent` headers):
     ```text
     User-agent: __usage_ai-training
     Disallow: /
     Allow: /press-kit/
     ```
   - Wildcard `User-agent: *` groups do **not** apply to `__usage_ai-training`; operators may give narrower proprietary tokens (`ClaudeBot`, `Google-Extended`) precedence.
   - **Coordinated `2026-10-30` Industry Rollout (Asynchronous):** Anthropic began rolling out support upon announcement (with specific `ClaudeBot` rules taking precedence); Google announced plans targeting early 2027 (falling back to `Google-Extended` treatment where `Google-Extended` is omitted; [Google Search Blog, 2026-10-30](https://developers.google.com/search/blog/2026/10/ai-training-control)); Microsoft set an intended effective date of **2027-02-01** alongside Bing page controls ([Bing Blog, 2026-10-30](https://blogs.bing.com/search/2026/10/your-content-your-choice-clearer-preferences-for-training-and-grounding/)); and OpenAI announced intent to implement in the coming months ([OpenAI, 2026-10-30](https://openai.com/index/helping-websites-express-ai-training-preferences/)). Because schedules diverge, publishers cannot yet rely on `__usage_ai-training` alone as universal December 2026 enforcement.

#### 2.1.4 Cloudflare `Content-Signal` & Late-2026 `content-use` Extension

Launched under CC0 on **2025-09-24** ([Cloudflare Blog](https://blog.cloudflare.com/content-signals-policy/), [contentsignals.org](https://contentsignals.org/)), `Content-Signal` was deployed across millions of domains via Cloudflare's managed `robots.txt` (**Bot Preference Sync**) ahead of IETF `aipref` completion.

- **Core Signals:** `search`, `ai-input` (RAG, grounding, real-time AI search answers), and `ai-train` (training/fine-tuning), each accepting `yes` or `no` (omission = neutral). Managed Cloudflare preambles explicitly declare restrictions as **express reservations of rights under EU DSM Directive 2019/790 Article 4**.
- **Late-2026 `content-use` Extension (`2026-11-02`):** Cloudflare added a fourth non-boolean field, **`use`**, to managed `robots.txt` ([Cloudflare Managed `robots.txt` Docs](https://developers.cloudflare.com/bots/additional-configurations/managed-robots-txt/)):
  ```text
  User-Agent: *
  Content-signal: search=yes, ai-train=no, use=reference
  Allow: /
  ```
  - `use=immediate`: Interact with the page, but store and reuse nothing.
  - `use=reference`: Index, excerpt, and link back (Cloudflare's managed default).
  - `use=full`: Summarize, ingest, and reproduce.
  Cloudflare's Browser Run `/crawl` endpoint enforces `contentUse` commitments against this directive, and Cloudflare experimentally pairs it with RFC 7239 `Forwarded: for="openai";use="reference"` on Intermediary-signed requests so downstream operators signal their post-fetch commitment in-band ([Cloudflare Web Bot Auth Docs](https://developers.cloudflare.com/bots/reference/bot-verification/web-bot-auth/)).
- **Ecosystem Friction:** Google Search Console can flag `Content-Signal` lines as unrecognized syntax (Cloudflare reports zero observed crawl-rate impact), and Google has not committed to honoring `Content-Signal` over native `Google-Extended`/`robots.txt` controls.

#### 2.1.5 W3C TDMRep, `X-Robots-Tag`, `<meta name="robots">`, and `llms.txt` v2.1

- **W3C TDM Reservation Protocol (`TDMRep`):** Archived as a W3C Final Community Group Report on **2024-05-10** ([CG-FINAL-tdmrep-20240510](https://www.w3.org/community/reports/tdmrep/CG-FINAL-tdmrep-20240510/), resolved from `https://www.w3.org/2022/tdmrep`; not a W3C Recommendation). *(Archival note: the Community Group's live ReSpec source at `w3c-cg.github.io/tdm-reservation-protocol/spec/index.html` omits a fixed `publishDate`, causing ReSpec to render dynamic dates and advertise non-existent dated W3C archive URLs such as `CG-FINAL-tdmrep-20260903/` which return 404; Section 8 details this discrepancy.)* Expresses EU DSM Article 4 reservations via three mechanisms:
  1. Origin JSON array at `/.well-known/tdmrep.json` (ordered rules with `location` using `*`/`$` wildcards; **first matching rule wins**; `tdm-reservation: 1` reserves rights, `0` explicitly does not; optional `tdm-policy` points to an **ODRL JSON-LD** license policy).
  2. HTTP response headers: `tdm-reservation: 1|0` and optional `tdm-policy: <url>`.
  3. Embedded metadata: HTML `<meta name="tdm-reservation" content="1|0">`, plus EPUB 2/3 and PDF XMP metadata.
  - **Processing Priority (§6.7):** More local declarations supersede origin-wide rules (**embedded markup -> HTTP headers -> `/.well-known/tdmrep.json`**). Critically, an explicit `tdm-reservation: 0` on a page or HTTP header overrides a site-wide `1` in `tdmrep.json`, while an absent value preserves the outer setting.
- **`X-Robots-Tag` & `<meta name="robots">`:** Search-engine conventions ([Google Robots Metadata Spec, verified 2026-12-08](https://developers.google.com/search/docs/crawling-indexing/robots-meta-tag)) governing per-resource presentation (`noindex`, `nofollow`, `nosnippet`, `max-snippet:N`, `noarchive`), with `X-Robots-Tag` supporting non-HTML assets (PDFs, images) and optional bot prefixes (`X-Robots-Tag: googlebot: nosnippet`). Blocking a URL in `robots.txt` prevents a crawler from seeing a page's `noindex` tag, so separately linked URLs may remain indexed without content. Platform-originated **`noai`** and **`noimageai`** directives (e.g., [DeviantArt guidance](https://www.deviantart.com/team/journal/UPDATE-All-Deviations-Are-Opted-Out-of-AI-Datasets-934500371)) remain voluntary; **Google Search does not recognize or honor `noai`/`noimageai`**.
- **`llms.txt` (v2.1):** Informal community proposal originally published `2024-09-03` and revised to **v2.1** in November 2026 ([llmstxt.org](https://llmstxt.org/), [change history](https://llmstxt.org/changes.html)). `llms.txt` is *not* an opt-out or access-control format—it is a curated Markdown guide helping LLM coding/documentation agents find clean Markdown alternates (`.md`). Version 2.1 adds path-scoped placement (`/docs/llms.txt`), relative links, an optional `Base URL:`, and HTTP `Link` / HTML `<link>` discovery (`rel="describedby"`, `rel="alternate" type="text/markdown"`). Chrome Lighthouse added an optional `llms-txt` audit (`2026-05-05`; missing file is non-failing), and platforms like Mintlify generate it automatically; however, **Google Search does not use `llms.txt` for ranking or AI Overviews**, and production consumption rates across LLM providers remain largely unverified *(self-reported / secondary)*.

**Worked Multi-Signal Evaluation *(inferred)*:** Suppose `/articles/` is crawlable in `robots.txt`, declares `Content-Signal: search=yes, ai-train=no`, a specific article returns `X-Robots-Tag: noindex`, and an RSL license permits a named commercial subscriber to display excerpts. A cooperative crawler may retrieve the article to discover these signals; a public search engine honors `noindex`; a general training pipeline sees an explicit refusal; and the commercial subscriber evaluates excerpting against its bilateral agreement. Collapsing all planes into a single boolean `allowed: true` loses every one of these distinctions.

---

### 2.2 Cryptographic Bot & Agent Authentication

#### 2.2.1 IETF Web Bot Auth (`draft-ietf-webbotauth-httpsig-protocol-01`) & RFC 9421 Wire Mechanics

Infrastructure-based bot verification (double-reverse DNS and static JSON CIDR feeds) breaks for AI agents executing on elastic, multi-tenant cloud infrastructure and hosted browsers where egress IPs are ephemeral and shared. **Web Bot Auth** shifts identity proof to the HTTP layer by profiling **[RFC 9421](https://www.rfc-editor.org/rfc/rfc9421)** (HTTP Message Signatures), **[RFC 9651](https://www.rfc-editor.org/rfc/rfc9651)** (Structured Fields), **[RFC 7638](https://www.rfc-editor.org/rfc/rfc7638)** / **[RFC 8037](https://www.rfc-editor.org/rfc/rfc8037)** (JWK Thumbprints & Ed25519 OKP), and **[RFC 9530](https://www.rfc-editor.org/rfc/rfc9530)** (`Content-Digest`).

```mermaid
sequenceDiagram
    participant Agent as Automated Client / Agent
    participant Edge as Origin / Edge WAF Verifier
    participant Dir as Agent Key Directory (HTTPS)

    Note over Agent,Edge: Optional negotiation (draft-ietf-webbotauth-httpsig-protocol-01 Sec 5.3)
    Agent->>Edge: GET /protected (unsigned)
    Edge-->>Agent: 401/403 + Accept-Signature (tag web-bot-auth, covering @authority and signature-agent)

    Note over Agent,Edge: Signed request (-01 Dictionary format)
    Agent->>Edge: GET /protected + Signature-Agent + Signature-Input + Signature (Ed25519)

    alt Key (normalized_URL, keyid) not in verifier cache
        Edge->>Dir: GET Key Set URL (HTTPS, NO redirects, HTTP 200 only)
        Dir-->>Edge: 200 OK (JWKS + Content-Digest + optional/redistributed Appendix B proof)
        Edge->>Edge: Verify TLS + optional Appendix B proof + cache on (URL, keyid)
    end

    Edge->>Edge: Verify created <= now < expires, tag=="web-bot-auth", covered components, signature
    Edge->>Edge: Apply origin policy (Allow / Rate-limit / 402 / Block)
    Edge-->>Agent: 200 OK (or policy response)
```

Normative requirements of **[`draft-ietf-webbotauth-httpsig-protocol-01` (2026-10-29)](https://datatracker.ietf.org/doc/draft-ietf-webbotauth-httpsig-protocol/)**:

1. **Mandatory Covered Components (§5.2, §5.2.1):**
   - At least one of `@authority` (RFC 9421 §2.2.3) or `@target-uri` (§2.2.2).
   - The signer's own `Signature-Agent` Dictionary member: `"signature-agent";key="sig1"`.
   - **Replay-Scope Warning:** Signing `@authority` alone binds the assertion to the *origin*, not the HTTP method, path, query, or body—an intermediary or observer could replay the signature against any path on that authority until `expires`. High-assurance requests SHOULD additionally cover `@method`, `@path`, `@query-param` (resilient to proxy query reordering), and `content-digest` (RFC 9530) for request bodies.
2. **Mandatory `@signature-params` (§5.2):**
   - `created`: Integer Unix timestamp (seconds).
   - `expires`: Integer Unix timestamp; RECOMMENDED to be at most **24 hours** after `created` (production edges such as Cloudflare recommend ~60 seconds).
   - `keyid`: Base64url-encoded **SHA-256 JWK Thumbprint** per RFC 7638 §3.2 (RSA/EC) or RFC 8037 Appendix A.3 (Ed25519: canonical JSON `{"crv":"Ed25519","kty":"OKP","x":"..."}`). Note that JWK `alg` and IANA HTTP Signature `alg` use distinct registries.
   - `tag`: MUST equal `"web-bot-auth"`.
   - `alg` (recommended; e.g., `ed25519`, `ecdsa-p256-sha256`, `rsa-pss-sha512`; post-quantum `ml-dsa-44` is under active development in `cloudflare/web-bot-auth` `main`) and `nonce` (optional in `-01` §5.2.3, delegating replay policy to RFC 9421 §7.2.2).
3. **`Signature-Agent` Wire Format & The December 2026 Interoperability Split (§5.2.1, Appendix E.2):**
   - **IETF WG `-01` Normative Dictionary Form (MUST for conforming signers):**
     ```http
     Signature-Agent: sig2="https://signature-agent.test/.well-known/http-message-signatures-directory"
     Signature-Input: sig2=("@authority" "signature-agent";key="sig2");created=1735689600;keyid="poqkLGiymh_W0uP6PZFw-dvez3QJT5SolqXBCW38r0U";alg="ed25519";expires=1735689660;nonce="...";tag="web-bot-auth"
     Signature: sig2=:CGokAoY/FrPpyuzTe1Fb2kLTAH9Idw6qSFd1+D77r1firsMRCxeuLu5e6O+ek3zQgDMAzjiXtLVfqE00xnABCQ==:
     ```
     Every member value MUST be a bare `https://` URI String Item with **no parameters** (verifiers MUST ignore members carrying parameters; `-01` dropped earlier `directory`/`jwks_uri`/`cimd` parameters). Every URI is now a direct JWK Set URL; query strings are fetched verbatim but stripped when normalizing the agent identity (§5.5).
   - **Legacy `sf-string` Form (Appendix E.2.2 — STILL REQUIRED BY CLOUDFLARE PRODUCTION EDGE):**
     ```http
     Signature-Agent: "https://signature-agent.test"
     Signature-Input: sig2=("@authority" "signature-agent");created=...;keyid="...";alg="ed25519";expires=...;nonce="...";tag="web-bot-auth"
     ```
     Cloudflare's live documentation (`2026-10-08`, verified `2026-12-08`) still targets `draft-meunier-web-bot-auth-architecture-02` and `draft-meunier-http-message-signatures-directory-03`, explicitly **rejects** `@query-params` and component parameters including `;key=`, requires `Signature-Agent` as a quoted Structured String (not a Dictionary), and performs **no stateful nonce deduplication** (relying on short `expires` windows). Conversely, `-01` permits verifiers to accept legacy `sf-string` alongside Dictionary syntax (unambiguously distinguishable because a String Item begins with `"` whereas a Dictionary key begins with an identifier).
4. **Multiple Signatures & Chaining (§5.2.2):** When multiple agents handle one request (e.g., an AI orchestrator driving a hosted browser), each attaches its own labeled signature (`sig1`, `sig2`). To prevent RFC 9421 §7.3.7 signature-lifting attacks, an outer signature covering `"signature";key=X` MUST also cover `"signature-input";key=X` *and every component identifier listed inside `"signature-input";key=X`*. Verifiers validate each signature independently; chaining proves co-presence, not user consent or legal delegation.
5. **Key Discovery, Compound Caching & Possession Proof (§5.4, §5.5, Appendix B):**
   - **Compound Cache Key (§5.4):** Verifiers MUST cache keys under **`(normalized_URL, keyid)`**, never `keyid` alone; two domains can legitimately publish the same key, and bare `keyid` indexing enables cross-domain impersonation.
   - **Strict Fetch & SSRF Hardening (§5.5, §6.7):** Fetches MUST use HTTPS, MUST return HTTP `200 OK`, **MUST NOT follow redirects**, and MUST enforce SSRF controls (blocking private/loopback/link-local IPs, bounding response size/timeout/concurrency, negative caching). At the origin-controlled well-known path `/.well-known/http-message-signatures-directory`, the media type is `application/http-message-signatures-directory+json` *(requested for IANA registration in §8; direct IANA registry lookup returned 404 on `2026-12-08`)* and any JWK `kid` MUST match the RFC 7638/8037 thumbprint. Arbitrary JWKS URLs may carry operator-chosen `kid` values, requiring verifiers to compute thumbprints directly.
   - **Directory Possession Proof (§5.5.3, Appendix B):** Directories SHOULD self-sign responses with each published key using `tag="http-message-signatures-directory"`, `created`, `expires`, and covered components **`("@authority";req "content-digest")`**. This proof is optional on direct HTTPS fetches by the verifier, **mandatory when consuming redistributed key material** (without it, attribution degrades to thumbprint-only), and MUST be rejected if `created` is in the future.
   - **Rotation & Revocation (§5.5.2):** Publish new key alongside old key -> switch signers -> remove old key after `expires`. **No immediate revocation protocol exists**; compromised keys remain accepted until verifier caches refresh.
   - **Negotiation & Emerging Extensions (§5.3 & Dec 2026 Individual Drafts):** Origins SHOULD advertise signing requirements via `Accept-Signature` and MAY answer excess replay with `429`. Following **IETF 127 (`2026-11-18`)**, individual proposals target verification diagnostics ([`draft-suresh-webbotauth-verification-outcome-03`](https://datatracker.ietf.org/doc/draft-suresh-webbotauth-verification-outcome/), `2026-12-05`, RFC 9457 Problem Details) and provider-signed human-initiation claims ([`draft-kunstmann-webbotauth-initiation-assertion-00`](https://datatracker.ietf.org/doc/draft-kunstmann-webbotauth-initiation-assertion/), `2026-12-07`), alongside registry, hosted-directory, capacity-management, and anonymous-bot drafts.

#### 2.2.2 Vendor Verified-Bot, Signed-Agent & Continuity Programs (December 2026)

| Vendor / Platform | Program / Feature | Verification Methods | Classification & Labels | Operational Scope & Late-2026 Reality |
|---|---|---|---|---|
| **Cloudflare** | Verified Bots & BotBase ([docs](https://developers.cloudflare.com/bots/concepts/bot/verified-bots/), [Radar](https://developers.cloudflare.com/changelog/post/2026-11-09-radar-bots-directory-botbase/)) | Web Bot Auth (Ed25519; legacy `sf-string`), published IP list + UA, rDNS | Merged Signed Agents into Verified Bots (`2026-07-01`): **`Direct`** vs. **`Intermediary`** access; declared uses (`Search`, `Agent`, `Training`) | Requires Bot Submission Form + hosted directory + acceptable behavior; experimental `Forwarded` header for transitive trust; Radar exposes access level and signature metadata |
| **AWS WAF** | Bot Control `Version_4.0` (CloudFront) / `Version_6.0` (Regional) + AWS Agent Registry + Bedrock AgentCore Browser | RFC 9421 Web Bot Auth + DNS domain-ownership validation in Agent Registry; IP/rDNS for legacy bots | `awswaf:managed:aws:bot-control:bot:web_bot_auth:verified`, `invalid`, `expired`, `unknown_bot` + bot/vendor labels | CloudFront since `2025-11-21` (`Version_4.0`); standard commercial Regional resources (ALB, API Gateway, AppSync) since `2026-07-14` (`Version_6.0`); Agent Registry expanded `2026-11-20` ([blog](https://aws.amazon.com/blogs/networking-and-content-delivery/writing-aws-waf-policy-for-webbotauth-bots-registered-with-aws-agent-registry/)) |
| **Akamai** | Bot Manager / Bot & Agent Control ([*Signed vs. Signaled*, 2026-12-02](https://www.akamai.com/blog/security/signed-vs-signaled-what-ai-agent-identity-proves)) | Web Bot Auth (RFC 9421), IP/rDNS, TLS/ASN profiling, Visa TAP & Skyfire KYA | Explicitly separates **cryptographically signed** vs. **infrastructure-signaled** vs. silent agents *(self-reported)* | Emphasizes that operator key possession leaves end-user identity, consent, and intent unresolved |
| **DataDome** | Bot Protect ([Bot Authentication Docs](https://docs.datadome.co/docs/bot-authentication)) | Dedicated UA + Web Bot Auth (RFC 9421) + two-way DNS authentication | Cryptographic identity decoupled from continuous behavioral/intent scoring *(self-reported)* | Customers configure per-bot policy; exact WG `-01` parity across all edge deployments unverified |
| **HUMAN Security** | Applications Protection (Agent Trust Levels) & [`human-verified-ai-agent`](https://github.com/HumanSecurity/human-verified-ai-agent) | Commercial: cryptographic verification + behavioral telemetry; OSS repo: RFC 9421 Ed25519 demo with mock verifier | Commercial **High / Medium / Low** agent trust levels ([docs](https://docs.humansecurity.com/applications/about-agent-trust-levels)) | Behavior can demote even a cryptographically verified agent; keep OSS demo (`2025-07-21`) distinct from commercial edge product |
| **Fastly** | Bot Management + PAT + Skyfire KYA + TollBit | `VERIFIED-BOT` verifies source IP ownership against claimed vendor ([blog, 2026-10-13](https://www.fastly.com/blog/ai-bot-cosplay)); separate PAT, Skyfire, and TollBit integrations | Network-verified bots vs. impostors (observed ~6.3M impostor requests/24 h *(self-reported)*) | Co-editor of RSL 1.0 & Privacy Pass RFC 9576; general customer-available WG `-01` verifier unverified |
| **Google & Bing** | Official Crawler Verification ([Google](https://developers.google.com/crawling/docs/crawlers-fetchers/verify-google-requests), [Bing](https://www.bing.com/webmasters/help/how-to-verify-bingbot-3905dc26)) + [Google WBA Experiment (`2026-10-13`)](https://developers.google.com/crawling/docs/crawlers-fetchers/web-bot-auth) | Double-rDNS (`*.googlebot.com`, `*.google.com`, `*.googleusercontent.com`; `*.search.msn.com`) + JSON CIDR feeds + partial experimental Google WBA | Distinct crawler/fetcher IP classes; Google signs only selected requests from selected agents | Google co-authors `draft-ietf-webbotauth-httpsig-protocol-01` while keeping rDNS/JSON canonical for Search |
| **Browserbase** | Verified Identity, Web Bot Auth (beta), & Contexts ([docs](https://docs.browserbase.com/platform/identity/web-bot-auth)) | Hosted Chromium + partner recognition *(self-reported)* + account-enabled WBA beta + persistent Contexts | Classified as an **Intermediary** in Cloudflare's ecosystem | Partner recognition, request signing, cookie continuity, and account authority remain four distinct properties |

*Agentic Commerce Note:* Payment networks **Visa** (*Trusted Agent Protocol*, TAP) and **Mastercard** (*Agent Pay*) also adopted RFC 9421 / Web Bot Auth as their HTTP-layer agent authentication primitive during late 2025–2026 *(secondary / corroborated by Cloudflare & Akamai blogs)*.

---

### 2.3 Anonymous Attestation & Cryptographic Access Tokens

While Web Bot Auth *names* an automated operator, privacy-preserving clients require the complementary guarantee: proving legitimacy (device attestation or prior challenge completion) **without disclosing identity or enabling cross-site linkability**.

#### 2.3.1 IETF Privacy Pass Core Triad (RFC 9576–9578) & Late-2026 WG Status

Published `2024-06-13`, the Privacy Pass triad defines four logical roles—**Client**, **Attester**, **Issuer**, and **Origin**—using blind cryptographic signatures so issuance cannot be linked to redemption (recognizing that network addresses, timing, or small issuer populations can still shrink anonymity sets):

- **[RFC 9576 (Informational)](https://www.rfc-editor.org/rfc/rfc9576)** (*Architecture*): Specifies split vs. joint deployment models and anonymity-set requirements (issuer key rotation cadence and `origin_info` cardinality).
- **[RFC 9577 (Proposed Standard)](https://www.rfc-editor.org/rfc/rfc9577)** (*HTTP Authentication Scheme*): Defines the `PrivateToken` scheme. An Origin challenges via `WWW-Authenticate: PrivateToken challenge=<base64url(TokenChallenge)>, token-key=<base64url(pk)>`, where `TokenChallenge` encodes a 2-byte `token_type`, length-prefixed `issuer_name`, `redemption_context` (`0` bytes = non-interactive; `32` bytes = fresh/interactive), and `origin_info` (empty = cross-origin; host list = origin-bound). Clients redeem single-use tokens via `Authorization: PrivateToken token=<base64url(Token)>` (carrying `token_type`, 32-byte client nonce, 32-byte SHA-256 challenge digest, `token_key_id`, and authenticator). Origins must maintain shared spent-token state to prevent double-spending.
- **[RFC 9578 (Proposed Standard)](https://www.rfc-editor.org/rfc/rfc9578)** (*Issuance Protocols*): Standardizes `/.well-known/private-token-issuer-directory` (`application/private-token-issuer-directory`) and two IANA-registered token types:
  - **`0x0001` — `VOPRF(P-384, SHA-384)`:** **Privately verifiable** (Origin shares the Issuer's private verification key or delegates verification; `Nk=48`, `Nid=32`).
  - **`0x0002` — `Blind RSA (2048-bit)`:** **Publicly verifiable** (`RSABSSA-SHA384-PSS-Deterministic` / `PSSZERO`; any Origin verifies offline with the Issuer's SPKI public key; `Nk=256`, `Nid=32`).

**Live Privacy Pass WG Status (IETF Datatracker API verified `2026-12-08`):**
- **Active — Closest to RFC:** **[`draft-ietf-privacypass-batched-tokens-10`](https://datatracker.ietf.org/doc/draft-ietf-privacypass-batched-tokens/)** (`2026-12-03`, expires `2027-05-06`; Phoenix R&D / Cloudflare) is in **`IESG Evaluation`** (`Submitted to IESG for Publication`, `Expert Reviews OK`, `IANA OK - Actions Needed`), enabling multi-token issuance per round trip.
- **Expired / Lapsed Extensions:** Contrary to naive reads of Datatracker event timestamps, **`draft-ietf-privacypass-arc-protocol-01`** and **`arc-crypto-01`** (Anonymous Rate-Limited Credentials) **expired on `2026-09-03`** and are marked **`Dead WG Document`** (following the earlier expiration of `rate-limit-tokens-06`). Three other WG extensions—`public-metadata-issuance-03` (`Waiting for WG Chair Go-Ahead`), `auth-scheme-extensions-03` (`Waiting for WG Chair Go-Ahead`), and `expiration-extension-00` (`In WG Last Call`)—**lapsed on `2026-11-14`/`16`** awaiting refresh or chair progression.

#### 2.3.2 Apple / Cloudflare / Fastly Private Access Tokens (PAT)

**Private Access Tokens (PAT)** deploy RFC 9576–9578 (`0x0002` Blind RSA) backed by Apple platform attestation across iOS, iPadOS, and macOS ([Apple Automatic Verification, 2026-01-05](https://support.apple.com/en-us/102591); [Fastly PAT architecture](https://www.fastly.com/documentation/solutions/demos/pat)). Apple attests an eligible device and Apple Account to a separate Issuer (Cloudflare or Fastly) over a blinded request so Apple never observes which Origin is visited and the Issuer/Origin never sees the Apple Account or device serial.

In **Cloudflare Turnstile** and **Managed Challenges** ([Cloudflare PAT Docs](https://developers.cloudflare.com/cloudflare-challenges/reference/private-access-tokens/)), eligible Apple browsers automatically answer hidden `WWW-Authenticate: PrivateToken` probes to waive visible challenges. On unsupported environments (Linux, standard Windows Chrome, headless browsers), the PAT subresource probe returns an expected **`401`** and the flow falls back to JavaScript challenges—so automation telemetry must **never** miscount an internal PAT `401` as a blocked page.

#### 2.3.3 W3C WICG / Chrome Private State Tokens (PST)

**Private State Tokens** (formerly *Trust Tokens*; [WICG/trust-token-api](https://github.com/WICG/trust-token-api), [Chrome PST Guide](https://developer.chrome.com/docs/privacy-security/private-state-tokens/developer-guide)) shipped by default in Chrome 115+ and **explicitly survived Google's 2025–2026 Privacy Sandbox deprecation wave**: Google's live [Privacy Sandbox Feature Status](https://privacysandbox.google.com/overview/status) (`2026-11-20`, verified `2026-12-08`) lists **Private State Tokens** under **"Continue to support"** alongside CHIPS, FedCM, and Storage Partitioning, while Topics, Protected Audience, Attribution Reporting, Shared Storage, and Fenced Frames are **"Deprecated and removed"** and IP Protection is **"Discontinue"**.

PST differs fundamentally from PAT in both trust root and wire interface: a **first-party web Issuer** (such as an identity provider, payment processor, or anti-fraud vendor where a human user has authenticated history) mints blind tokens into the browser's persistent token jar via `fetch(..., { privateToken: { version: 1, operation: 'token-request' } })`; a third-party **Redeemer** later requests `token-redemption` and receives a `Sec-Redemption-Record`. Because PST uses its own browser-mediated API and permissions policy, **an origin issuing RFC 9577 `PrivateToken` HTTP challenges cannot assume a PST-capable Chrome browser will answer them**.

---

### 2.4 Monetization & Agentic Licensing Standards (HTTP 402 & Edge Gateways)

#### 2.4.1 Enforcement Coupling & Settlement Sequence Flows

[RFC 9110 §15.5.3](https://www.rfc-editor.org/rfc/rfc9110#section-15.5.3) reserves `402 Payment Required` for future use without defining wire syntax. In 2025–2026, operational `402` and edge-licensing rails filled that gap. Because a `402` challenge directed solely at declared bots has zero standalone deterrent power if anonymous browser-like requests still receive `200 OK`, production deployments strictly couple **edge bot classification**, **cryptographic agent identity**, and **verifiable settlement**.

```mermaid
sequenceDiagram
    participant Bot as Identified Crawler / Agent
    participant Edge as Edge WAF / Resource Server
    participant Rail as Settlement Rail (Cloudflare / x402 Facilitator / RSL OLP)

    rect rgb(235, 245, 255)
        Note over Bot,Rail: Flow A - Cloudflare Pay Per Crawl (Fiat / Credit-Backed)
        Bot->>Edge: GET /article (Web Bot Auth signed)
        Edge-->>Bot: 402 Payment Required + crawler-price: USD 0.01
        Bot->>Edge: GET /article + crawler-exact-price: USD 0.01 (covered by WBA signature)
        Edge->>Rail: Verify registered WBA billing identity and meter charge
        Edge-->>Bot: 200 OK + crawler-charged: USD 0.01 + Content
    end

    rect rgb(240, 255, 240)
        Note over Bot,Rail: Flow B - Linux Foundation x402 v2 (Multi-Scheme)
        Bot->>Edge: GET /article
        Edge-->>Bot: 402 Payment Required + PAYMENT-REQUIRED (Base64 JSON v2)
        Bot->>Edge: GET /article + PAYMENT-SIGNATURE (Base64 JSON + auth sig)
        Edge->>Rail: POST /verify then POST /settle (Facilitator -> Chain or cloudflare:402)
        Rail-->>Edge: SettlementReceipt (tx hash or commitment)
        Edge-->>Bot: 200 OK + PAYMENT-RESPONSE (Base64 JSON) + Content
    end

    rect rgb(255, 248, 235)
        Note over Bot,Rail: Flow C - RSL 1.0 + Open License Protocol (OAuth2 / CAP)
        Bot->>Edge: GET /robots.txt or 402 + Link rel="license" type="application/rsl+xml"
        Bot->>Rail: OLP POST /token (OAuth2 client_credentials + license terms)
        Rail-->>Bot: Access Token (token_type="License")
        Bot->>Edge: GET /article + Authorization: License token (CAP)
        Edge-->>Bot: 200 OK + Content
    end
```

#### 2.4.2 Cloudflare's Three Commercial Surfaces

Cloudflare separates automated-access monetization across three distinct products that answer different accounting questions:

1. **AI Crawl Control (GA) & Pay Per Crawl (Private Beta since `2025-07-01`):** AI Crawl Control inventories crawler traffic and applies Allow/Block/Charge rules ([docs](https://developers.cloudflare.com/ai-crawl-control/features/pay-per-crawl/what-is-pay-per-crawl/)). Under **Pay Per Crawl**, unpaid requests receive `402` with `crawler-price: USD 0.01` (dynamic origin/Worker pricing also documented in the [changelog](https://developers.cloudflare.com/ai-crawl-control/changelog/)). Enrolled crawlers retry with `crawler-exact-price` or send `crawler-max-price` proactively; **the price header MUST be covered in `Signature-Input`** by a registered Web Bot Auth key (Stripe-backed; Cloudflare acts as Merchant of Record). Successful access returns `200 OK` with `crawler-charged` (and `crawler-error` on failures). **Idempotency Gap:** Pay Per Crawl defines **no wire-level idempotency key**; an interrupted `200 OK` response after edge metering risks double billing on naive retry.
2. **Monetization Gateway (Closed Beta launched `2026-09-30`, docs updated `2026-11-01`):** Applies **x402** payment rules to web pages, APIs, datasets, and MCP tools ([docs](https://developers.cloudflare.com/monetization-gateway/)). Currently restricted to **US-based buyers and sellers** in closed beta.
3. **Pay Per Use (Licensing Beta announced `2026-09-30`):** A separate opt-in licensing program ([Cloudflare Blog](https://blog.cloudflare.com/pay-per-use/)) where AI buyers offer to pay for defined downstream uses, publishers opt in, and buyers report downstream usage for settlement—not a per-request HTTP wire protocol.

#### 2.4.3 Linux Foundation `x402` Protocol (v2)

Originally launched by Coinbase (**v2 announced `2025-12-11`**; [blog](https://x402.org/x402-v2-launch/)) and transferred into the neutral **Linux Foundation x402 Foundation** on **`2026-04-02`** ([`x402-foundation/x402`](https://github.com/x402-foundation/x402), Apache-2.0, active commits `2026-12-08`; backed by Coinbase, Cloudflare, Stripe, AWS, Google, Microsoft, Visa, Mastercard, Circle, Shopify, and Amex), **x402 v2** separates **Types**, **Schemes**, and **Transports** (`HTTP`, `MCP`, `A2A`):

- **HTTP v2 Wire Binding ([`specs/transports-v2/http.md`](https://github.com/x402-foundation/x402/blob/main/specs/transports-v2/http.md)):** Replaces v1's `X-PAYMENT` / `X-PAYMENT-RESPONSE` headers and `maxAmountRequired` field:
  - `402` **`PAYMENT-REQUIRED`** (Base64 JSON): `"x402Version": 2`, top-level object `"resource": { "url", "description", "mimeType" }`, and `"accepts": [{ "scheme", "network", "amount", "asset", "payTo", "maxTimeoutSeconds", "extra" }]` using **CAIP-2** network IDs (`eip155:84532`, `solana:...`, `cloudflare:402`).
  - Request **`PAYMENT-SIGNATURE`** (Base64 JSON): `"x402Version": 2`, `"resource"`, `"accepted"` (echoed chosen requirement), and `"payload"`.
  - Response **`PAYMENT-RESPONSE`** (Base64 JSON): `{ "success", "transaction", "network", "payer", "errorReason"? }`.
- **Facilitator Interface:** Standardizes `GET /supported`, `POST /verify`, and `POST /settle`, decoupling resource servers from chain nodes and gas management. Verification, resource execution, transaction broadcast, and confirmed settlement are distinct events (an unconfirmed EVM tx may remain `settlement_pending`).
- **Four Official Schemes (`specs/schemes/`):**
  1. **`exact`:** Fixed per-request transfer across 20+ chains (EVM, Solana SVM, Aptos, Sui, Starknet, Lightning, XRPL, etc.). On EVM, supports gasless **EIP-3009** (`transferWithAuthorization` with random 32-byte nonces for lock-free concurrency on USDC/EURC) and generic ERC-20 **Permit2** (`x402ExactPermit2Proxy`).
  2. **`upto`:** Metered/variable ceiling authorization settled for actual usage afterward. Per live [`scheme_upto_evm.md`](https://github.com/x402-foundation/x402/blob/main/specs/schemes/upto/scheme_upto_evm.md) (verified `2026-12-08`), EVM `upto` supports **both** native **EIP-3009** (`receiveWithAuthorization` into `x402UptoERC3009Proxy`, atomically paying actual usage and refunding unused funds when `extra.assetTransferMethod: "eip3009"` is declared) **and** **Permit2** (`x402UptoPermit2Proxy`, default).
  3. **`batch-settlement`:** High-frequency off-chain aggregation via cumulative EVM/SVM vouchers OR the credit-backed **`cloudflare:402`** binding ([`scheme_batch_settlement_cloudflare.md`](https://github.com/x402-foundation/x402/blob/main/specs/schemes/batch-settlement/scheme_batch_settlement_cloudflare.md)), where the client covers `PAYMENT-SIGNATURE` with **Web Bot Auth (RFC 9421)** and Cloudflare settles in batches as Merchant of Record.
  4. **`auth-capture`:** Escrowed hold-and-capture lifecycle (`authorize`, `charge`, `capture`, `void`, `refund`, `reclaim` after deadline).
- **Key Extensions (`specs/extensions/`):** **`payment-identifier`** (client-supplied idempotency key bound to `{scheme, network, asset, amount, payTo, path, method}` preventing double-charging on retries), `http-message-signatures`, `eip2612_gas_sponsoring`, `erc20_gas_sponsoring`, `extension-offer-and-receipt`, `bazaar`, and `sign-in-with-x`.

#### 2.4.4 Really Simple Licensing (RSL 1.0), TollBit, and Skyfire

- **RSL 1.0 (`RSL-SPEC-1.0`, Recommendation published `2025-12-10`):** Published by the nonprofit RSL Collective with editors from Condé Nast, Ziff Davis, Schema.org, Yahoo, Automattic, O'Reilly Media, and Fastly ([rslstandard.org/rsl](https://rslstandard.org/rsl)).
  - **XML Vocabulary (`https://rslstandard.org/rsl`, `application/rsl+xml`):** `<content url="...">` scopes `<license>` blocks declaring `<permits type="usage">` and `<prohibits type="usage">` across **six** normative usage tokens—**`all`**, **`ai-all`**, **`ai-train`**, **`ai-input`**, **`ai-index`**, and **`search`**—plus `<payment>` models (free, subscription, pay-per-crawl, pay-per-inference, `<custom>`), `<reporting>`, and `<legal>`. Prohibitions win conflicts within effective scope.
  - **Discovery & Enforcement:** Discovered via `robots.txt` `License:`, HTTP `Link` / HTML `<link>` (`rel="license" type="application/rsl+xml"`, including on `402`), or RSS `<rsl:content>`. Optional enforcement layers include **Open License Protocol (OLP)** (OAuth 2.0 extension issuing access tokens with `token_type="License"`), **Crawler Authorization Protocol (CAP)** (HTTP `License` authentication scheme), and **Encrypted Media Standard (EMS)**.
- **TollBit:** Two-sided publisher/AI content marketplace. Issues short-lived, single-use JWTs (`TollbitToken` bound to target URL audience, registered AgentID `User-Agent`, token type, validity window, and `jti`; [docs](https://docs.tollbit.com/docs/tokens)). Crucially, Fastly's published TollBit integration ([docs](https://www.fastly.com/documentation/guides/integrations/non-fastly-services/tollbit/)) answers detected AI bots with an **HTTP `302` redirect** to `tollbit.<domain>` rather than HTTP `402`, so clients watching only `402` miss TollBit paywalls.
- **Skyfire (KYA & KYAPay):** Issues JWT credentials distinguishing **`kya`** (Know Your Agent principal identity), **`pay`**, and combined **`kya-pay`** tokens, validated at edges such as Fastly (`2026-06-10`) and Akamai via deployment headers (e.g., `skyfire-pay-id`; [docs](https://docs.skyfire.xyz/docs/kya)). Formalized in individual Internet-Draft **[`draft-skyfire-oauth-using-kyapay-tokens-03`](https://datatracker.ietf.org/doc/draft-skyfire-oauth-using-kyapay-tokens/)** (`2026-11-16`), covering carriage and composition with request signing at security intermediaries.

---

## 3. State of the Art & Latest Developments (Late 2025 – December 2026)

| Date | Milestone | Technical & Ecosystem Significance |
|---|---|---|
| **2025-07-01** | Cloudflare launches **Pay Per Crawl** (private beta) & default AI bot blocking | First global CDN edge deployment of HTTP `402` + Web Bot Auth billing (`crawler-price`) ([blog](https://blog.cloudflare.com/introducing-pay-per-crawl/)). |
| **2025-08-28** | Cloudflare launches **Signed Agents** program | Extends RFC 9421 signing to user-directed agents and hosted browsers ([blog](https://blog.cloudflare.com/signed-agents/)). |
| **2025-09-24** | Cloudflare ships **Content Signals Policy** (CC0) | Deploys `Content-Signal: search, ai-input, ai-train` across managed `robots.txt` with EU DSM Art. 4 framing ([blog](https://blog.cloudflare.com/content-signals-policy/)). |
| **2025-10-23** | IETF charters **`webbotauth` Working Group** | Formalizes cryptographic bot signing as an IETF Standards Track effort ([Datatracker](https://datatracker.ietf.org/wg/webbotauth/)). |
| **2025-11-21** | **AWS WAF Bot Control `Version_4.0`** adds Web Bot Auth for CloudFront | First hyperscaler WAF outside Cloudflare to validate RFC 9421 bot signatures ([AWS](https://aws.amazon.com/about-aws/whats-new/2025/11/aws-waf-web-bot-auth-support/)). |
| **2025-12-10 / 12-11** | **RSL 1.0** published (`12-10`); **x402 v2** announced (`12-11`) | Open licensing XML + OLP/CAP and multi-scheme HTTP `402` v2 enter production independently ([RSL](https://rslstandard.org/press/rsl-1-specification-2025), [x402](https://x402.org/x402-v2-launch/)). |
| **2025-12-15** | ***Ziff Davis v. OpenAI*** (S.D.N.Y., ECF 300) dismisses DMCA §1201 claim over `robots.txt` | Holds pleaded `robots.txt` allegations insufficient to establish an effective access control under DMCA §1201 ([opinion](https://business.cch.com/ipld/ZiffDavisOpenAi20251215.pdf)). |
| **2026-03-02** | Predecessor `draft-meunier-web-bot-auth-architecture-05` & `-directory-05` published | Final revisions of the original individual drafts (progression `-00`..`-05` from `2025-04-15`; expired `2026-09-03`). |
| **2026-04-02** | **x402** transitions to **Linux Foundation** (`x402-foundation`) | Establishes neutral multi-vendor governance (Coinbase, Cloudflare, Stripe, AWS, Google, Microsoft, Visa, Mastercard, Circle, Shopify, Amex). |
| **2026-07-01 / 07-14** | Cloudflare merges Signed Agents into Verified Bots (`Direct`/`Intermediary`); **AWS WAF `Version_6.0`** expands WBA to Regional resources | Transitive trust enters BotBase; AWS extends WBA beyond CloudFront to ALB, API Gateway, and AppSync ([AWS blog](https://aws.amazon.com/blogs/security/authenticate-legitimate-ai-agent-traffic-with-aws-waf-bot-control/)). |
| **2026-07-31** | ***Reddit v. SerpApi*** (S.D.N.Y. 1:25-cv-08736, Judge Engelmayer) MTD order | Sustains DMCA §1201(a)(1)(A) circumvention and §1201(a)(2) trafficking claims against scraping infrastructure targeting technical bot defenses (dismissing §1201(b)). |
| **2026-08-19 / 09-14** | `draft-ietf-aipref-attach-05` & `draft-ietf-aipref-vocab-08` published; Google Search Console gen-AI control rolls out worldwide (`08-31`) | Narrowed 3-token `aipref` vocabulary (`train-ai`, `ai-use`, `search`) and `robots.txt` `Content-Usage:` attachment; separate Google Search generative control. |
| **2026-09-01 / 09-03** | `draft-ietf-webbotauth-httpsig-protocol-00` adopted; `meunier-*` and Privacy Pass `arc-*` expire | Consolidates Web Bot Auth directory + protocol into one WG draft; `arc-protocol-01`/`arc-crypto-01` become `Dead WG Document`. |
| **2026-09-30** | Cloudflare announces **Monetization Gateway (x402 closed beta)** & **Pay Per Use (licensing beta)** | Splits Cloudflare monetization across access headers, x402 API/MCP gating (US-only), and downstream usage licensing. |
| **2026-10-13 / 10-29 / 10-30** | Google experimental WBA docs (`10-13`); **`draft-ietf-webbotauth-httpsig-protocol-01`** (`10-29`); coordinated **`__usage_ai-training`** industry launch (`10-30`) | `-01` mandates `sf-dictionary` `Signature-Agent` and direct JWKS URLs; Google, Microsoft, OpenAI, and Anthropic announce asynchronous rollout of shared training preference token. |
| **2026-11-02 to 11-20** | Cloudflare adds `content-use` (`11-02`) & Radar BotBase (`11-09`); `web-bot-auth` **`0.8.0`** (`11-10`); `draft-kelley-aipref-training-preference-signal-01` & IETF 127 (`11-16`/`18`); AWS Agent Registry WBA (`11-20`); `llms.txt` v2.1; Chrome confirms PST support (`11-20`) | Convergence on retention semantics (`use=*`), post-quantum ML-DSA-44 prototyping, DNS-validated agent registries, and retained Chrome PST support. |
| **2026-12-02 to 12-08** | Akamai *Signed vs. Signaled* (`12-02`); **`draft-ietf-privacypass-batched-tokens-10`** enters IESG Evaluation (`12-03`); `verification-outcome-03` (`12-05`) & `initiation-assertion-00` (`12-07`); EC GPAI Code of Practice (`12-07`) | Privacy Pass batched issuance nears RFC; Web Bot Auth ecosystem branches into verification diagnostics and human-initiation assertions. |
| **2026-12-09 to 12-12** | [`cloudflare/web-bot-auth` **`0.9.0`** (`12-09`)](https://github.com/cloudflare/web-bot-auth/commit/49cef4476146e1651908b3ef560b4538f49d96ac); [`draft-altanai-aipref-realtime-protocol-bindings` (`12-12`)](https://datatracker.ietf.org/doc/draft-altanai-aipref-realtime-protocol-bindings/) | Breaking Rust/TS release aligns crate to `draft-ietf-webbotauth-httpsig-protocol-01`, switches `rfc9309-compliance` to boolean, marks public Rust enums `#[non_exhaustive]`, fails closed on multi-line signature/directory headers, and enforces RFC 3986 `@query-param`; `aipref` expands toward real-time protocol bindings. |

---

## 4. Comparative Reference Matrices

### 4.1 Crawler Preference, Usage-Signal & Licensing Protocols

| Protocol | Attachment Points | Scope Granularity | Core Vocabulary / Semantics | Conflict Resolution | Legal / Regulatory Anchor | Enforcement Model |
|---|---|---|---|---|---|---|
| **`robots.txt` (RFC 9309)** | `/robots.txt` per origin | Origin `(scheme, host, port)` + path prefix + `User-agent` | `Allow`, `Disallow`; non-std `Crawl-delay` | Longest octet match MUST win; `Allow` SHOULD win tie; `5xx` = disallow all | Insufficient alone for DMCA §1201 (*Ziff Davis*, 2025) | Voluntary (unless mirrored by WAF) |
| **IETF `aipref`** (`vocab-08` / `attach-05`) | HTTP `Content-Usage` header; `robots.txt` `Content-Usage:` | Per-resource (header) or path prefix + UA (`robots.txt`) | `train-ai`, `ai-use`, `search` (`y`/`n`/unknown); `search=y` allows search-only internal training | **Most restrictive (`n`) wins** across combined statements; contracts override | Designed for EU DSM Art. 4 / AI Act Art. 53(1)(c) (Draft, no WG consensus) | Voluntary |
| **Shared Training Token** (`kelley-01`) | `robots.txt` `User-agent: __usage_ai-training` | Origin + standard REP path rules | Standard `Allow`/`Disallow` mapped to AI training | Standard RFC 9309 rules; narrow vendor tokens may override; `*` does not apply | Industry self-regulation (Google/MS/OpenAI/Anthropic) | Voluntary (phased into 2027) |
| **Cloudflare `Content-Signal`** | `robots.txt` `Content-Signal:` | Origin + UA group | `search`, `ai-input`, `ai-train` (`yes`/`no`); `use=immediate\|reference\|full` | Last signal in group; managed block prepended above origin file | Preamble explicitly cites EU DSM Art. 4 reservation | Voluntary text + optional Bot Preference Sync WAF block |
| **W3C TDMRep** | `/.well-known/tdmrep.json`, HTTP header, HTML `<meta>`, EPUB/PDF | Path wildcard (`*`/`$`) or per-asset | `tdm-reservation: 1\|0` + optional ODRL `tdm-policy` URL | First matching rule in JSON; **local (`meta`/header) overrides origin file** (incl. `0` over `1`) | Purpose-built for EU DSM Art. 4 opt-out | Voluntary / legal notice |
| **`X-Robots-Tag` / `<meta robots>`** | HTTP header; HTML `<head>` | Per-resource (HTML or binary) | `noindex`, `nofollow`, `nosnippet`, `max-snippet`; non-std `noai`/`noimageai` | Most restrictive directive typically applies | No statutory status; Google ignores `noai`/`noimageai` | Voluntary (search engine policy) |
| **RSL 1.0** | `robots.txt` `License:`, HTTP `Link`, HTML `<link>`, RSS | Content URL scope + `<license>` block | XML `<permits>`/`<prohibits>` (`all`, `ai-all`, `ai-train`, `ai-input`, `ai-index`, `search`) + `<payment>` | Prohibition wins; unlisted usage denied when `<permits>` is set | Contractual/copyright licensing + OLP | Voluntary discovery + hard enforcement via OLP/CAP/EMS |
| **`llms.txt` (v2.1)** | `/llms.txt`, subtree `llms.txt`, `Link` `rel=alternate`/`describedby` | Site or path subtree | Curated Markdown index, `Base URL:`, `.md` alternates | N/A (navigation aid, not restriction) | None | Cooperative (docs/coding agents) |

### 4.2 Major AI Bot & Search User-Agent Tokens & Verification Endpoints (Verified 2026-12-08)

| Operator | Product Token(s) | Functional Plane | Primary Verification Method / Feed | Key Policy Distinctions |
|---|---|---|---|---|
| **OpenAI** | `GPTBot`, `OAI-SearchBot`, `ChatGPT-User`, `OAI-AdsBot` | Training / Search / User Fetch / Ads | Role-specific CIDR JSON (`gptbot.json`, `searchbot.json`, `chatgpt-user.json`, `adsbot.json`) | Single crawl may serve both training & search when both allowed; `ChatGPT-User` may fall outside REP |
| **Anthropic** | `ClaudeBot`, `Claude-SearchBot`, `Claude-User` | Training / Search / User Fetch | Consolidated CIDR JSON ([`claude.com/crawling/bots.json`](https://claude.com/crawling/bots.json)) | Documents disallowing `Claude-User` in `robots.txt`; honors `Crawl-delay`; rolling out `__usage_ai-training` |
| **Google** | `Googlebot`, `Google-Extended`, `GoogleOther` | Search / Control Token / R&D | Double-rDNS (`*.googlebot.com`, `*.google.com`, `*.googleusercontent.com`) + split JSON feeds + experimental WBA | Ignores `Crawl-delay`; `429` = `5xx`; separate Search Console control for Search generative features (`2026-08-31`) |
| **Microsoft** | `Bingbot`, `__usage_ai-training` (2027), page tags | Search & Copilot / Training / Grounding | Double-rDNS (`*.search.msn.com`) + [`bingbot.json`](https://www.bing.com/toolbox/bingbot.json) (refresh daily) | Honors `Crawl-delay`; announced `ai-training:disallow`, `ai-grounding:disallow`, `DisallowExtended` targeting `2027-02-01` |
| **Apple** | `Applebot`, `Applebot-Extended` | Search / Training Control Token | rDNS (`*.applebot.apple.com`) + published JSON | `Applebot-Extended` opts out of Apple Intelligence training without impacting Siri/Spotlight |
| **Perplexity** | `PerplexityBot`, `Perplexity-User` | Search Citations / User Fetch | Separate published IP lists ([docs](https://www.perplexity.ai/docs/resources/perplexity-crawlers)) | Disclaims foundation-model training *(self-reported)*; `Perplexity-User` generally ignores REP |
| **Common Crawl** | `CCBot` | Open Web Archive (LLM Training) | Published IPv4/IPv6 ranges (rDNS IPv4 only; IPv6 limitation noted) | Honors REP (5 redirects) & `Crawl-delay`; separate **Opt-Out Ledger** for downstream legal exclusions |
| **Meta / Amazon / ByteDance** | `Meta-ExternalAgent`, `meta-webindexer`, `meta-externalfetcher`, `Amazonbot`, `Bytespider` | Training / Search / User Fetch | Operator ASN/rDNS documentation | Included in Cloudflare's default managed `robots.txt` AI training disallow list |

### 4.3 Cryptographic Identity vs. Anonymous Attestation Mechanisms

| Mechanism | Trust Question Answered | Cryptographic Primitive | Cross-Request Linkability | Key Discovery / Verification | Primary Deployment / Consumer | Headless Automation Suitability |
|---|---|---|---|---|---|---|
| **Web Bot Auth (`-01` / RFC 9421)** | *Which specific bot/agent operator sent this request?* | Ed25519, ECDSA, RSASSA-PSS (`ML-DSA-44` emerging) | **High (intentional)** — bound to `(URL, keyid)` | Direct HTTPS JWKS (`Signature-Agent` / well-known) | Cloudflare, AWS WAF, Akamai, DataDome, HUMAN | **First-class** (HTTP & browser tiers) |
| **Double-rDNS / CIDR JSON** | *Did this IP originate from a known crawler fleet?* | DNS + IP routing (non-cryptographic) | High (IP-level) | `PTR` -> `A`/`AAAA` or periodic JSON poll | Googlebot, Bingbot, OpenAI, Anthropic, Fastly | Static-egress fleets only |
| **Mutual TLS (mTLS)** | *Does this client hold a CA-signed X.509 cert?* | TLS client certificate handshake | High (cert DN) | Pre-configured CA trust store | B2B APIs, private enterprise crawlers | Poor for open web (bilateral PKI) |
| **Privacy Pass `0x0001` (VOPRF)** | *Was this client attested by the Origin's Issuer?* | `VOPRF(P-384, SHA-384)` (RFC 9578 §5) | **Unlinkable** (blinded) | Origin shares Issuer private verification key | Single-operator CDN/origin ecosystems | Requires completing issuer attestation |
| **Privacy Pass `0x0002` (Blind RSA)** | *Was this client attested by a publicly trusted Issuer?* | Blind RSA 2048-bit RSABSSA-SHA384-PSS (RFC 9578 §6) | **Unlinkable** (blinded) | Public SPKI via `/.well-known/private-token-issuer-directory` | Apple PAT, Cloudflare Turnstile, Fastly | Blocked without OS/attester eligibility |
| **Apple PAT** | *Is this a genuine, non-abusive Apple device?* | Privacy Pass `0x0002` + Apple device/account attester | **Unlinkable** across origins | Cloudflare / Fastly public issuers | Safari & native iOS/iPadOS/macOS apps | **Unavailable** on Linux/cloud headless fleets |
| **Chrome PST (WICG)** | *Did a trusted web Issuer vouch for this browser profile?* | Blind signatures in browser token jar | **Unlinkable** (bounded issuer metadata) | Issuer key commitment directory | Chrome 115+ anti-fraud ("Continue to support") | Needs persistent Chrome profile + issuer earn |

### 4.4 HTTP 402 & Agentic Monetization Protocols

| Protocol / Scheme | Trigger & Discovery | Payment Rail & Settlement Timing | Identity / Auth Coupling | Idempotency / Replay Protection | Intermediary / Merchant of Record | Status (2026-12-08) |
|---|---|---|---|---|---|---|
| **Cloudflare Pay Per Crawl** | `402` + `crawler-price: USD X` | Fiat (Stripe); deferred billing | Mandatory WBA covering `crawler-*-price` | **None at wire level** (interrupted `200` is ambiguous) | Cloudflare | Private Beta (waitlist) |
| **Cloudflare Pay Per Use** | Opt-in publisher licensing program | Buyer-reported downstream usage settlement | Commercial onboarding / reporting | Programmatic usage reporting (non-HTTP-402) | Cloudflare | Licensing Beta (`2026-09-30`) |
| **x402 v2 `exact`** | `402` + `PAYMENT-REQUIRED` (Base64 JSON) | On-chain per request (EIP-3009 or Permit2; 20+ chains) | Wallet signature; optional WBA | Random 32-byte nonces + `payment-identifier` ext. + finalized chain state | Non-custodial Facilitator | Production / Active LF Spec |
| **x402 v2 `upto`** | `402` + `PAYMENT-REQUIRED` (`scheme: "upto"`) | Metered ceiling -> settles actual via `x402UptoERC3009Proxy` or `x402UptoPermit2Proxy` | Wallet signature (`eip3009` or `permit2`) | Same + on-chain `authorizationState` / `nonceBitmap` / deadline | Facilitator + Proxy Contract | Active LF Spec v2 |
| **x402 v2 `batch-settlement`** | `402` + `PAYMENT-REQUIRED` (EVM/SVM or `cloudflare:402`) | Cumulative off-chain vouchers or Cloudflare credit batching | Wallet vouchers OR mandatory WBA covering `PAYMENT-SIGNATURE` (`cloudflare:402`) | Serialized cumulative channel state (EVM/SVM); no wire idempotency key on `cloudflare:402` | Facilitator / Cloudflare (`cloudflare:402`) | Active LF Spec / Monetization Gateway Closed Beta (US) |
| **x402 v2 `auth-capture`** | `402` + `PAYMENT-REQUIRED` (`scheme: "auth-capture"`) | Escrowed hold -> capture / void / refund / `reclaim` | Wallet signature + escrow contract | Smart contract state machine + deadline | Smart contract + Facilitator | Active LF Spec v2 |
| **RSL 1.0 + OLP / CAP** | `robots.txt` `License:`, `Link`, or `402` | Flexible (subscription, per-crawl, per-inference, custom) | OAuth 2.0 `token_type="License"` + CAP `License` scheme | OAuth token scopes & license server accounting | RSL Collective or publisher license server | Recommendation 1.0 (`2025-12-10`) |
| **TollBit** | Edge **`302` redirect** to `tollbit.<domain>` | Marketplace billing | Single-use `TollbitToken` JWT + registered AgentID UA | Token `jti` + single-use enforcement | TollBit | Production (Fastly / publisher network) |
| **Skyfire (KYAPay)** | Edge / API KYA check (`skyfire-pay-id`, `kyapay-tokens-03`) | USDC / Skyfire network ledger | `kya` / `pay` / `kya-pay` JWTs + optional request signing | Token `jti` / network ledger | Skyfire | Production (Fastly & Akamai integrations) |

---

## 5. Defense vs. Automation Engineering Trade-offs, Legal Governance & Goodfetch Alignment

### 5.1 Core Engineering Trade-offs

1. **The "Honesty Tax" vs. Durable Access Lanes:** Presenting a declared bot identity via `User-Agent` and Web Bot Auth exposes a crawler to sites that categorically block automation—creating an immediate "honesty tax" relative to unauthenticated browser traffic. Conversely, as WAFs combine behavioral scoring with identity verification and U.S. courts scrutinize circumvention of technical access controls (*Reddit v. SerpApi*, `2026-07-31`), declared cryptographic identity paired with explicit licensing or `402` settlement provides the only durable, enterprise-auditable path for sites that monetize or permit automated access.
2. **Transitive Trust & Multi-Tenant Blast Radius:** When a hosted browser or crawling service signs traffic for thousands of independent customers under one key, one abusive tenant jeopardizes the entire platform's verified standing. Defenders responded with **Intermediary** labels (Cloudflare BotBase), multi-signature chaining (`-01` §5.2.2), and behavioral trust demotion (HUMAN, DataDome). Automation platforms must isolate signing keys, `Signature-Agent` URIs, and egress pools per tenant rather than pooling disparate customers behind one shared credential.
3. **Wire-Format Transition Risk (`-01` Dictionary vs. Cloudflare Legacy String):** Signers in December 2026 face a live incompatibility between IETF `-01` (`Signature-Agent: sig1="https://..."` + `"signature-agent";key="sig1"`) and Cloudflare's production edge (`Signature-Agent: "https://..."` + `"signature-agent"`, rejecting `;key=`). Production engines need configurable wire profiles (or `Accept-Signature` negotiation) and conformance tests covering both profiles.
4. **Directory Fetch SSRF vs. Cache-Window Revocation Lag:** Dynamic resolution of untrusted `Signature-Agent` URLs creates an SSRF amplification surface (mitigated in `-01` §6.7 via strict HTTPS, zero redirects, private-IP blocking, bounded concurrency/size, and negative caching). Because Web Bot Auth has no OCSP/CRL revocation channel, signers must balance short `Cache-Control` TTLs (faster compromise containment) against verifier fetch latency and availability coupling.
5. **Exactly-Once Payment State Machines Under Network Faults:** An interrupted HTTP response after sending a signed payment creates an unavoidable distributed-systems ambiguity where naive retries cause double debiting. Production payment clients must reserve budgets *before* transmitting, journal payment intents durably, attach `payment-identifier` idempotency keys whenever advertised, and—on interruption—query **finalized settlement state** (EIP-3009 `authorizationState`, Permit2 `nonceBitmap`, Solana finalized `lastValidBlockHeight`) rather than local clocks to classify the outcome as `settled`, `still_able_to_settle` (resend identical payload only), `unable_to_settle` (safe to re-sign), or `unprovable` (human reconciliation required—mandatory for Cloudflare Pay Per Crawl and `cloudflare:402`, which lack wire idempotency keys).
6. **Non-Portability of Platform Attestation (PAT/PST):** Headless Linux infrastructure cannot mint Apple PATs (requiring Apple device/account attestation) or high-trust Chrome PSTs (requiring persistent authenticated browser history). Engines must treat internal `401` PAT subresource probes as non-fatal challenge handshakes rather than terminal page blocks.

### 5.2 Regulatory & Judicial Governance Boundary

- **European Union (DSM Directive & AI Act):** [Directive (EU) 2019/790](https://eur-lex.europa.eu/eli/dir/2019/790/oj/eng) Article 4 permits text and data mining of lawfully accessible works unless rightsholders expressly reserve rights by appropriate means, including machine-readable means for online content (Article 3 separately covers qualifying research and cultural-heritage institutions). [Regulation (EU) 2024/1689 (AI Act)](https://eur-lex.europa.eu/eli/reg/2024/1689/oj/eng) Article 53(1)(c) obligates covered general-purpose AI (GPAI) model providers to implement copyright-compliance policies that identify and honor such reservations, supported by the European Commission's voluntary [GPAI Code of Practice (updated `2026-12-07`)](https://digital-strategy.ec.europa.eu/en/policies/contents-code-gpai) and its [TDM opt-out protocol consultation (`2025-12-16`)](https://digital-strategy.ec.europa.eu/en/consultations/commission-launches-consultation-protocols-reserving-rights-text-and-data-mining-under-ai-act-and). These instruments confer legal significance on machine-readable opt-outs without enshrining a single mandatory syntax across all cases.
- **United States Case Law (`2025–2026`):**
  - ***Ziff Davis v. OpenAI*** (S.D.N.Y., ECF 300, `2025-12-15`; [opinion](https://business.cch.com/ipld/ZiffDavisOpenAi20251215.pdf)): Dismissed DMCA §1201 claims grounded in `robots.txt`, concluding pleaded `robots.txt` rules did not constitute an effective technological access control—a holding also discussed in a subsequent N.D. Cal. order ([`5:25-cv-10287`, `2026-11-19`](https://www.govinfo.gov/content/pkg/USCOURTS-cand-5_25-cv-10287/pdf/USCOURTS-cand-5_25-cv-10287-1.pdf)).
  - ***Reddit, Inc. v. SerpApi LLC et al.*** (S.D.N.Y., `1:25-cv-08736`, Judge Paul A. Engelmayer, `2026-07-31`): Largely denied motions to dismiss DMCA §1201(a)(1)(A) (circumvention of access controls) and §1201(a)(2) (trafficking in circumvention tools) claims directed at infrastructure targeting technical bot-mitigation defenses (while dismissing §1201(b) because Google's SearchGuard operated as an access control rather than a copy control).
  - **Architectural Takeaway *(inferred)*:** Operator configuration (such as an internal flag or approval record) documents what the *operator* authorized its software to do; it never establishes *publisher* permission or a content license.

### 5.3 Goodfetch Architectural Alignment

Goodfetch's architecture across Collie and Foxhound aligns cleanly with the four-plane governance model while enforcing strict product and wording boundaries:

- **Access Mode Separation (`docs/adr/0021`, `0086`, `0090`):** Three mutually exclusive per-Session modes—`standard` (default), `identified` (`goodfetch-foxhound/<version>` UA + Ed25519 Web Bot Auth via `crates/goodfetch-engine/src/request_signing.rs`), and `stealth` (explicit opt-in)—cannot be mixed within one Session; escalation opens a new Session.
- **Crawl Politeness & `robots.txt` by Default (`docs/adr/0086`, `crates/goodfetch-engine/src/robots_txt.rs`):** Foxhound obeys RFC 9309 by default (`500 KiB` parse cap, `5`-redirect limit, `429`/`5xx`/unreachable treated as disallow with cached fallback, 24 h cache, `Crawl-delay` honored up to `30 s` ceiling, 1 in-flight request + 1 s per-domain delay), merging groups for `goodfetch-foxhound` plus an optional operator token before falling back to `*`. Pressing harder is recorded and restricted against model-controlled Clients (`#2446`). Direct Collie single-page navigations sit outside Foxhound's crawl `robots.txt` gate (`#2448`, `2026-11-10`).
- **AI-Use Signals (`docs/adr/0016`, `0086`, `crates/foxhound/goodfetch-fetch-tier/src/use_signals.rs`):** Separates `site_preferences.respect_robots_txt` (default on) from `site_preferences.respect_use_signals` (default off, evaluated against `site_preferences.purpose` ∈ `{search, ai-input, ai-train, collect}`), scanning HTML via single-pass Aho-Corasick and XML via `quick-xml`.
- **Paid Fetches & `payment_required` (`docs/adr/0045`, `0052`, `proving-ground/src/payments.rs`):** HTTP `402` and paywall redirects map to Block cause `payment_required`, which never triggers proxy rotation, session escalation, or stealth fallback. Paid fetches are Foxhound-only, strictly opt-in (`identified` sessions only, human-configured `pay_domains` allowlist, per-page price cap, non-Client currency Limit reserved before send, Effect-journaled), with hermetic Proving Ground tasks (`paid/1`–`paid/8`) testing the four-state interrupted-payment model (`settled`, `still_able_to_settle`, `unable_to_settle`, `unprovable`). ADR 0052 separately scopes human-approved Wall allowances without equating them to publisher licensing.
- **Public/Private & Wording Boundaries (`docs/adr/0018`, `0035`, `0150`, `wording.toml`):** Public documentation and research maintain strict separation between neutral standards analysis and private solver/adapter boundaries, and avoid restricted claims enforced by `wording.toml`.

---

## 6. Reassessment of Prior Repository Research & Live Codebase Audit

Auditing Goodfetch's prior research baseline (`rnd/adr/0002`, `rnd/lab/reports/identity-2026-10-08.md`, `rnd/research/competition/2026-12-02-oss-competitors-landscape.md`, `origin/research/stealth-state-of-the-art`, `origin/research/common-pitfalls`, `origin/research/paywall-consent-circumvention`, `docs/adr/0016`, `0021`, `0045`, `0086`, `proving-ground/src/*`, and `crates/*`) at commit `8422b1fd6a695bc5d7b221f790f716b9e234664c` surfaces **ten concrete deltas and codebase drifts**:

| Repo Artifact | Prior Statement or Inspected Code (`8422b1fd`) | Verified Reality (2026-12-08) | Verdict & Recommended Action |
|---|---|---|---|
| **`docs/adr/0045` (L68)** | States *"both Web Bot Auth drafts are still individual drafts."* | **Stale.** Both `draft-meunier-*-05` expired `2026-09-03` and were consolidated into WG draft **`draft-ietf-webbotauth-httpsig-protocol-00`** (`09-01`) -> **`-01`** (`10-29`). (`rnd/adr/0002` had noted `-00`, but `0045` reverted to older wording.) | Update ADR 0045 prose: justify `sf-string` explicitly as a *Cloudflare live edge compatibility constraint*, not individual-draft status. |
| **`Cargo.toml` (L374) & `crates/goodfetch-engine/src/request_signing.rs` (L341–345, L441–466)** | Pins `web-bot-auth = "0.7.0"` (`2026-04-22`). `RequestSigner` emits quoted `sf-string` `Signature-Agent` without `;key=`; `directory()` covers **only `Authority { req: false }`** (omits `;req` and `content-digest`). | `web-bot-auth` **`0.8.0`** shipped `2026-11-10` (and `main` adds `-01`, `@query-param`, `ML-DSA-44`). WG `-01` Appendix B requires directory proofs to cover **`("@authority";req "content-digest")`** and signers to emit `sf-dictionary` `Signature-Agent` (while Cloudflare live edge still requires `sf-string`). | **Concrete code drift.** Upgrade `directory()` to emit `Content-Digest` + `@authority;req` (updating `proving-ground/src/directory.rs`), bump `web-bot-auth`, and support dual wire profiles (`sf-string` / `sf-dictionary`). |
| **`crates/foxhound/goodfetch-fetch-tier/src/use_signals.rs` (L75–101, L131–145, L205–207)** | Maps `aipref` to `["ai-use", "bulk"]`, `["train-ai", "bulk"]`, `["bulk"]`, and `Search => &[]`; splits `Content-Usage` on `,` and **lowercases** keys; parses only `tdm-reservation == "1"` (ignores `"0"` override); RSL mapping omits `ai-index`. | **`vocab-08`** defines strictly **`train-ai`, `ai-use`, `search`** (no `bulk`), and RFC 9651 rejects uppercase keys (`unknown`, not lowercased). **`attach-05`** also attaches `Content-Usage:` inside `robots.txt`. **TDMRep §6.7** requires local `tdm-reservation: 0` to override origin `tdmrep.json` `1`. **RSL 1.0** includes `ai-index`. | **Concrete code drift.** Drop obsolete `bulk` (or isolate as legacy), parse `Content-Usage` with strict RFC 9651 case sensitivity, support `tdm-reservation: 0` overrides, include `ai-index` in RSL evaluation, and evaluate `search=n`. |
| **`crates/goodfetch-engine/src/robots_txt.rs` (L81, L253–278)** | Parses `Content-Signal` strictly as `Vec<(String, bool)>` (`yes`/`no`); does not parse `Content-Usage:` lines in `robots.txt`. | On `2026-11-02`, Cloudflare added **`use=immediate\|reference\|full`** (`content-use`) to managed `robots.txt`; `attach-05` adds `Content-Usage:` in `robots.txt`. | **Parser gap.** Preserve enum string values for `Content-Signal` (`use=*`) and add `Content-Usage:` group parsing. |
| **`proving-ground/src/payments.rs` (L574–590) & `facilitator.rs` (L34–67)** | Emits `"x402Version": 2` with **v1 fields**: `maxAmountRequired`, string `resource` inside `accepts[0]`, non-standard `facilitator`, and flat `scheme`/`network`/`paymentId` on `PaymentPayload`. | Live **x402 v2** (`specs/transports-v2/http.md`) uses **`amount`**, top-level object **`resource: {url, description, mimeType}`**, and nested **`accepted: {...}`** + `extensions` in `PaymentPayload`. | **Concrete schema drift.** Align `proving-ground` `paid/*` fixtures with the authoritative `x402-foundation/x402` v2 JSON schema. |
| **`docs/adr/0045` (L52, L64) & `attempt.rs` (L2499)** | Commits to `x402-rs` crate and describes Permit2 for EVM `upto`. Normal crawl requester in `crates/foxhound/goodfetch-crawl/src/delivery/attempt.rs` (L2499) still passes `paid: false`. | `x402-rs` on crates.io (`0.12.5`) was last published **`2026-01-21`** (predating late-2026 LF v2 evolutions). Live `scheme_upto_evm.md` supports **both EIP-3009 (`x402UptoERC3009Proxy`) and Permit2 (`x402UptoPermit2Proxy`)**. | Audit `x402-rs` maintenance before production reliance; include EIP-3009 `upto` verification paths; note clearly that `paid/*` currently verifies the local oracle rather than a live-money crawl loop. |
| **`proving-ground/src/directory.rs` & `raw_site/identity.rs`** | Fetches `http://` or inline `data:` directories and appends `/.well-known/http-message-signatures-directory` per legacy profile; Oct browser lab excluded out-of-process frames/workers. | WG `-01` mandates HTTPS-only direct JWKS URLs with zero redirects and compound `(URL, keyid)` caching. | Treat passing `identity/*` fixtures as proving local legacy signing hygiene, not production HTTPS `-01` conformance. |
| **`origin/research/common-pitfalls` (`2026-10-16`)** | Stated Google assumes no restrictions on `5xx`/`429` when no cached `robots.txt` copy exists; stated `Allow` tie-break without RFC `SHOULD` qualification. | Google's `2026-12-04` manual explicitly states: **"If there's no cached version available, Google stops crawling the site"** during the 12 h–30 d window (and separates DNS failures). RFC 9309 §2.2.2/§2.3.1.2 use `SHOULD` for equal-rule `Allow` and 5 redirects. | **Baseline correction applied** in Section 2.1.1. |
| **`origin/research/stealth-state-of-the-art` (`2026-10-10`) & `rnd/adr/0002`** | Argued the identity ecosystem favored an `identified` default (from R&D ADR 0002); listed AWS WAF WBA only at Nov 2025 CloudFront launch; omitted Privacy Pass/PAT/PST, `__usage_ai-training`, and `llms.txt`. | Product **ADR 0021** sets **`standard`** as default (`identified` opt-in). AWS WAF expanded WBA to Regional in `Version_6.0` (`2026-07-14`) + Agent Registry (`2026-11-20`). | **Architecture & coverage gaps closed** by Sections 2.1–2.3. |
| **What Still Holds** | RFC 9309 core matching (`500 KiB`, longest octet match, merged specific groups, original-authority redirect scope), *Ziff Davis* (`2025-12-15`), Cloudflare Direct/Intermediary (`2026-07-01`), TollBit Fastly `302`, ADR 0021/0045/0086 governance boundaries, and `wording.toml` separation. | Confirmed accurate as of **`2026-12-08`**. | Retain intact. |

**Proposed Conformance Measurement Cases *(inferred)*:** On owned Proving Ground fixtures, verify separately: (1) REP unavailable (`4xx` except `429`) vs. unreachable (`429`/`5xx`), 5 vs. 6 redirects, and cached-copy fallback; (2) `Content-Usage` uppercase rejection, `search=n`, `Content-Usage:` inside `robots.txt`, `Content-Signal` `use=*`, and local `tdm-reservation: 0` overriding origin `tdmrep.json` `1`; (3) dual Web Bot Auth profiles (`sf-string` vs. `-01` `sf-dictionary`), key rotation under warm directory caches, and `("@authority";req "content-digest")` directory proofs; and (4) x402 v2 canonical JSON schemas under interruption after authorization, after settlement, and before receipt delivery.

---

## 7. Verified Primary Sources & Bibliography

All primary URLs below were verified live on **2026-12-08**:

### IETF RFCs, Working Group Registers & Internet-Drafts
1. [RFC 9309 — Robots Exclusion Protocol (2022-09-09)](https://www.rfc-editor.org/rfc/rfc9309)
2. [RFC 9110 — HTTP Semantics (2022-06)](https://www.rfc-editor.org/rfc/rfc9110)
3. [RFC 9421 — HTTP Message Signatures (2024-02-14)](https://www.rfc-editor.org/rfc/rfc9421)
4. [RFC 9530 — Digest Fields (2024-02)](https://www.rfc-editor.org/rfc/rfc9530)
5. [RFC 9651 — Structured Field Values for HTTP (2024-09)](https://www.rfc-editor.org/rfc/rfc9651)
6. [RFC 7638 — JSON Web Key (JWK) Thumbprint (2015-09)](https://www.rfc-editor.org/rfc/rfc7638)
7. [RFC 8037 — CFRG ECDH and Signatures in JOSE (2017-01)](https://www.rfc-editor.org/rfc/rfc8037)
8. [RFC 9576 — The Privacy Pass Architecture (2024-06-13)](https://www.rfc-editor.org/rfc/rfc9576)
9. [RFC 9577 — The Privacy Pass HTTP Authentication Scheme (2024-06-13)](https://www.rfc-editor.org/rfc/rfc9577)
10. [RFC 9578 — Privacy Pass Issuance Protocols (2024-06-13)](https://www.rfc-editor.org/rfc/rfc9578)
11. [IANA HTTP Message Signature Registry (verified 2026-12-08)](https://www.iana.org/assignments/http-message-signature/http-message-signature.xhtml) & [IANA Privacy Pass Registry](https://www.iana.org/assignments/privacy-pass/privacy-pass.xhtml) & [IANA Media Types Registry](https://www.iana.org/assignments/media-types/media-types.xhtml)
12. [IETF `aipref` WG Register](https://datatracker.ietf.org/wg/aipref/documents/), [`draft-ietf-aipref-vocab-08` (2026-09-14)](https://datatracker.ietf.org/doc/draft-ietf-aipref-vocab/), [`draft-ietf-aipref-attach-05` (2026-08-19)](https://datatracker.ietf.org/doc/draft-ietf-aipref-attach/), and [IETF 127 AIPREF Minutes (2026-11-16)](https://datatracker.ietf.org/doc/minutes-127-aipref/)
13. [`draft-kelley-aipref-training-preference-signal-01` (2026-11-16)](https://datatracker.ietf.org/doc/draft-kelley-aipref-training-preference-signal/)
14. [IETF `webbotauth` WG Register](https://datatracker.ietf.org/wg/webbotauth/documents/), [`draft-ietf-webbotauth-httpsig-protocol-01` (2026-10-29)](https://datatracker.ietf.org/doc/draft-ietf-webbotauth-httpsig-protocol/), [IETF 127 Web Bot Auth Minutes (2026-11-18)](https://datatracker.ietf.org/doc/minutes-127-webbotauth/), and expired predecessors [`draft-meunier-web-bot-auth-architecture-05`](https://datatracker.ietf.org/doc/draft-meunier-web-bot-auth-architecture/history/) & [`draft-meunier-http-message-signatures-directory-05`](https://datatracker.ietf.org/doc/draft-meunier-http-message-signatures-directory/history/)
15. [`draft-suresh-webbotauth-verification-outcome-03` (2026-12-05)](https://datatracker.ietf.org/doc/draft-suresh-webbotauth-verification-outcome/), [`draft-kunstmann-webbotauth-initiation-assertion-00` (2026-12-07)](https://datatracker.ietf.org/doc/draft-kunstmann-webbotauth-initiation-assertion/), and [`draft-skyfire-oauth-using-kyapay-tokens-03` (2026-11-16)](https://datatracker.ietf.org/doc/draft-skyfire-oauth-using-kyapay-tokens/)
16. [IETF `privacypass` WG Register](https://datatracker.ietf.org/wg/privacypass/documents/), [`draft-ietf-privacypass-batched-tokens-10` (IESG Evaluation, 2026-12-03)](https://datatracker.ietf.org/doc/draft-ietf-privacypass-batched-tokens/), and expired [`draft-ietf-privacypass-arc-protocol-01`](https://datatracker.ietf.org/doc/draft-ietf-privacypass-arc-protocol/) / [`public-metadata-issuance-03`](https://datatracker.ietf.org/doc/draft-ietf-privacypass-public-metadata-issuance/) / [`expiration-extension-00`](https://datatracker.ietf.org/doc/draft-ietf-privacypass-expiration-extension/)

### W3C, Linux Foundation & Open Industry Specifications
17. [W3C TDMRep — Final Community Group Report (`CG-FINAL-tdmrep-20240510`, 2024-05-10)](https://www.w3.org/community/reports/tdmrep/CG-FINAL-tdmrep-20240510/) & [CG ReSpec Editor Copy](https://w3c-cg.github.io/tdm-reservation-protocol/spec/index.html)
18. [Really Simple Licensing (`RSL-SPEC-1.0`, Recommendation 2025-12-10)](https://rslstandard.org/rsl) & [Release Announcement](https://rslstandard.org/press/rsl-1-specification-2025)
19. [x402 Foundation (Linux Foundation) — Core Specification v2 (`x402-foundation/x402`)](https://github.com/x402-foundation/x402/blob/main/specs/x402-specification-v2.md), [HTTP Transport v2](https://github.com/x402-foundation/x402/blob/main/specs/transports-v2/http.md), [`exact` EVM](https://github.com/x402-foundation/x402/blob/main/specs/schemes/exact/scheme_exact_evm.md), [`upto` EVM](https://github.com/x402-foundation/x402/blob/main/specs/schemes/upto/scheme_upto_evm.md), [`batch-settlement` EVM](https://github.com/x402-foundation/x402/blob/main/specs/schemes/batch-settlement/scheme_batch_settlement_evm.md), [`batch-settlement` Cloudflare](https://github.com/x402-foundation/x402/blob/main/specs/schemes/batch-settlement/scheme_batch_settlement_cloudflare.md), [`auth-capture`](https://github.com/x402-foundation/x402/blob/main/specs/schemes/auth-capture/scheme_auth_capture.md), [`payment-identifier` Extension](https://github.com/x402-foundation/x402/blob/main/specs/extensions/payment_identifier.md), and [x402 v2 Launch Post (2025-12-11)](https://x402.org/x402-v2-launch/)
20. [Cloudflare Content Signals Policy (`contentsignals.org`)](https://contentsignals.org/)
21. [`llms.txt` Proposal v2.1 (`llmstxt.org`)](https://llmstxt.org/), [Change History](https://llmstxt.org/changes.html), and [Chrome Lighthouse `llms-txt` Audit (2026-05-05)](https://developer.chrome.com/docs/lighthouse/agentic-browsing/llms-txt)
22. [WICG Private State Token API (`WICG/trust-token-api`)](https://github.com/WICG/trust-token-api)

### Vendor Documentation, Engineering Blogs & Reference Crates
23. **Cloudflare:** [Web Bot Auth Docs (2026-10-08)](https://developers.cloudflare.com/bots/reference/bot-verification/web-bot-auth/), [Verified Bots (2026-11-12)](https://developers.cloudflare.com/bots/concepts/bot/verified-bots/), [Radar BotBase Changelog (2026-11-09)](https://developers.cloudflare.com/changelog/post/2026-11-09-radar-bots-directory-botbase/), [Managed `robots.txt` & `content-use` (2026-11-02)](https://developers.cloudflare.com/bots/additional-configurations/managed-robots-txt/), [Pay Per Crawl Docs](https://developers.cloudflare.com/ai-crawl-control/features/pay-per-crawl/use-pay-per-crawl-as-ai-owner/crawl-pages/), [Monetization Gateway Docs (2026-11-01)](https://developers.cloudflare.com/monetization-gateway/), [Pay Per Use Blog (2026-09-30)](https://blog.cloudflare.com/pay-per-use/), [Monetization Gateway Blog (2026-09-30)](https://blog.cloudflare.com/monetization-gateway-beta/), [PAT Reference](https://developers.cloudflare.com/cloudflare-challenges/reference/private-access-tokens/), and [`cloudflare/web-bot-auth` Crate (`0.8.0`, 2026-11-10)](https://github.com/cloudflare/web-bot-auth)
24. **AWS:** [CloudFront WBA Launch (2025-11-21)](https://aws.amazon.com/about-aws/whats-new/2025/11/aws-waf-web-bot-auth-support/), [Regional `Version_6.0` WBA Blog (2026-07-14)](https://aws.amazon.com/blogs/security/authenticate-legitimate-ai-agent-traffic-with-aws-waf-bot-control/), [AWS Agent Registry WBA (2026-11-20)](https://aws.amazon.com/about-aws/whats-new/2026/11/agent-registry-webbotauth-support/), and [WAF Policy & Labels Guide (2026-11-20)](https://aws.amazon.com/blogs/networking-and-content-delivery/writing-aws-waf-policy-for-webbotauth-bots-registered-with-aws-agent-registry/)
25. **Google & Chrome:** [`robots.txt` Spec (2026-12-04)](https://developers.google.com/crawling/docs/robots-txt/robots-txt-spec), [Robots Meta & `X-Robots-Tag`](https://developers.google.com/search/docs/crawling-indexing/robots-meta-tag), [Generative AI Controls (2026-11-24)](https://developers.google.com/search/docs/fundamentals/gen-ai-controls), [Search Console Gen-AI Control](https://support.google.com/webmasters/answer/16908024), [Shared AI Training Control Blog (2026-10-30)](https://developers.google.com/search/blog/2026/10/ai-training-control), [Experimental Web Bot Auth (2026-10-13)](https://developers.google.com/crawling/docs/crawlers-fetchers/web-bot-auth), [Verify Google Crawlers (2026-11-23)](https://developers.google.com/crawling/docs/crawlers-fetchers/verify-google-requests), [Privacy Sandbox Feature Status (2026-11-20)](https://privacysandbox.google.com/overview/status), and [Chrome PST Guide](https://developer.chrome.com/docs/privacy-security/private-state-tokens/developer-guide)
26. **Microsoft, OpenAI, Anthropic, Apple, Perplexity, Common Crawl:** [Bing Publisher Controls (2026-10-30)](https://blogs.bing.com/search/2026/10/your-content-your-choice-clearer-preferences-for-training-and-grounding/), [Verify Bingbot](https://www.bing.com/webmasters/help/how-to-verify-bingbot-3905dc26), [OpenAI Bots Docs](https://developers.openai.com/api/docs/bots), [OpenAI Shared Signal Post (2026-10-30)](https://openai.com/index/helping-websites-express-ai-training-preferences/), [Anthropic Crawler Controls](https://support.claude.com/en/articles/8896518-does-anthropic-crawl-data-from-the-web-and-how-can-site-owners-block-the-crawler), [Apple Automatic Verification (2026-01-05)](https://support.apple.com/en-us/102591), [About Applebot (2026-09-04)](https://support.apple.com/en-us/119829), [Perplexity Crawlers](https://www.perplexity.ai/docs/resources/perplexity-crawlers), and [Common Crawl `CCBot`](https://commoncrawl.org/ccbot) / [Opt-Out Ledger (2025-09-17)](https://commoncrawl.org/blog/common-crawl-foundation-opt-out-registry)
27. **Akamai, DataDome, HUMAN, Fastly, Browserbase, TollBit, Skyfire, `x402-rs`:** [Akamai *Signed vs. Signaled* (2026-12-02)](https://www.akamai.com/blog/security/signed-vs-signaled-what-ai-agent-identity-proves), [DataDome Bot Auth](https://docs.datadome.co/docs/bot-authentication), [HUMAN Agent Trust Levels](https://docs.humansecurity.com/applications/about-agent-trust-levels) & [`human-verified-ai-agent`](https://github.com/HumanSecurity/human-verified-ai-agent), [Fastly `VERIFIED-BOT` (2026-10-13)](https://www.fastly.com/blog/ai-bot-cosplay) / [PAT Demo](https://www.fastly.com/documentation/solutions/demos/pat) / [TollBit Integration](https://www.fastly.com/documentation/guides/integrations/non-fastly-services/tollbit/) / [Skyfire Edge (2026-06-10)](https://www.fastly.com/blog/how-fastly-skyfire-enable-trusted-agentic-commerce-at-the-edge), [Browserbase Web Bot Auth](https://docs.browserbase.com/platform/identity/web-bot-auth), [TollBit Tokens](https://docs.tollbit.com/docs/tokens), [Skyfire KYA](https://docs.skyfire.xyz/docs/kya), and [`x402-rs` (`0.12.5`, 2026-01-21)](https://github.com/x402-rs/x402-rs)

### Regulatory & Judicial Primary Sources
28. [EU DSM Directive 2019/790 (Articles 3–4, 2019-04-17)](https://eur-lex.europa.eu/eli/dir/2019/790/oj/eng)
29. [EU AI Act Regulation 2024/1689 (Article 53, 2024-06-13)](https://eur-lex.europa.eu/eli/reg/2024/1689/oj/eng)
30. [European Commission GPAI Code of Practice (2026-12-07)](https://digital-strategy.ec.europa.eu/en/policies/contents-code-gpai) & [TDM Consultation (2025-12-16)](https://digital-strategy.ec.europa.eu/en/consultations/commission-launches-consultation-protocols-reserving-rights-text-and-data-mining-under-ai-act-and)
31. [*Ziff Davis v. OpenAI*, S.D.N.Y. ECF 300 (2025-12-15)](https://business.cch.com/ipld/ZiffDavisOpenAi20251215.pdf) & [N.D. Cal. `5:25-cv-10287` Order (2026-11-19)](https://www.govinfo.gov/content/pkg/USCOURTS-cand-5_25-cv-10287/pdf/USCOURTS-cand-5_25-cv-10287-1.pdf)
32. *Reddit, Inc. v. SerpApi LLC et al.*, S.D.N.Y. Case No. `1:25-cv-08736`, MTD Opinion & Order (Judge Paul A. Engelmayer, `2026-07-31`; verified via secondary legal summaries & docket coverage)

### Audited Goodfetch Repository Artifacts (Commit `8422b1fd6a695bc5d7b221f790f716b9e234664c`)
33. [Cargo.toml](../../../../Cargo.toml), [wording.toml](../../../../wording.toml), [ADR 0021](../../../../docs/adr/0021-standard-access-by-default-and-escalation-by-new-session.md), [ADR 0045](../../../../docs/adr/0045-payment-required-is-a-block-cause-and-paid-fetches-are-opt-in.md), [ADR 0052](../../../../docs/adr/0052-a-wall-allowance-lets-a-person-approve-reading-past-walls-by-generic-means.md), [ADR 0086](../../../../docs/adr/0086-a-crawl-obeys-robots-txt-and-sends-one-request-at-a-time-per-domain-by-default-and-pressing-harder-is-recorded.md), [R&D ADR 0002](../../../adr/0002-access-identity-stealth.md), [request_signing.rs](../../../../crates/goodfetch-engine/src/request_signing.rs), [robots_txt.rs](../../../../crates/goodfetch-engine/src/robots_txt.rs), [use_signals.rs](../../../../crates/foxhound/goodfetch-fetch-tier/src/use_signals.rs), [attempt.rs](../../../../crates/foxhound/goodfetch-crawl/src/delivery/attempt.rs), [proving-ground/src/directory.rs](../../../../proving-ground/src/directory.rs), [proving-ground/src/payments.rs](../../../../proving-ground/src/payments.rs), and [proving-ground/src/payments/facilitator.rs](../../../../proving-ground/src/payments/facilitator.rs)

---

## 8. Unverified Claims, Conflicting Evidence & Open Research Questions

1. **Cloudflare's Cutover Schedule from Legacy `sf-string` to IETF `-01` `sf-dictionary`:** Cloudflare's production docs (`2026-10-08`) still mandate `sf-string` and reject `;key=`, while `cloudflare/web-bot-auth` `main` targets `-01`. No public deprecation date or dual-acceptance cutover schedule on Cloudflare's live edge has been published.
2. **Cross-Vendor RFC 9421 Conformance Parity & IANA Media-Type Assignment:** While AWS WAF (`Version_6.0`), Akamai, DataDome, and HUMAN confirm RFC 9421 bot verification, public docs do not publish exhaustive rejection matrices (acceptance of `sf-dictionary` + `;key=`, stateful `nonce` checking, Appendix B directory proof enforcement on direct fetches, or `ML-DSA-44` support). Likewise, `application/http-message-signatures-directory+json` returned HTTP 404 in IANA's live media-type registry on `2026-12-08`, and general customer-facing WG `-01` verification at Fastly remains unverified.
3. **Convergence of `aipref`, `__usage_ai-training`, `Content-Signal`, and EU GPAI Opt-Out Lists:** `draft-ietf-aipref-vocab-08` carries an explicit no-consensus disclaimer, `__usage_ai-training` vendor support spans `2026–2027`, and the European Commission had not published a definitive binding list endorsing every syntax above as of `2026-12-08`.
4. **W3C TDMRep Archival URL Discrepancy:** `https://www.w3.org/2022/tdmrep` resolves to `CG-FINAL-tdmrep-20240510/`, whereas the CG's live ReSpec source at `w3c-cg.github.io/tdm-reservation-protocol/spec/index.html` lacks a pinned `publishDate` and dynamically generates dated W3C archive links (e.g., `CG-FINAL-tdmrep-20260903/`) that return 404.
5. **Empirical Web Adoption & Compliance Measurements:** Published adoption figures for `Content-Signal`, `tdmrep.json`, RSL 1.0, and `llms.txt` conflict heavily because Cloudflare auto-prepends `Content-Signal` on managed zones. Independent peer-reviewed late-2026 measurements of active publisher opt-in rates and actual crawler consumption/compliance (especially for `llms.txt` and `__usage_ai-training`) remain absent.
6. **HTTP 402 Commercial Economics & `x402-rs` Production Readiness:** Cloudflare Pay Per Crawl (private beta) and Monetization Gateway (US closed beta) do not publish GA dates, Merchant-of-Record fee structures, or chargeback SLAs; TollBit and Skyfire fee schedules and publisher counts remain *(self-reported)* or behind commercial onboarding. Similarly, `x402-rs` (`0.12.5` on crates.io, `2026-01-21`) requires a line-by-line audit against late-2026 LF x402 v2 specs (`upto` EIP-3009 proxy, `cloudflare:402`, `auth-capture`) before production reliance.
7. **Cross-Platform Hardware Attestation Beyond Apple PAT:** No non-Apple desktop browser (Windows/Linux Chrome, Firefox, Edge) has shipped a broadly deployed OS-hardware-backed equivalent of Apple PAT as of December 2026; cross-browser attestation proposals remain early-stage *(secondary)*.

---

## 9. Dual-Model Cross-Audit & Reconciliation Log

This canonical chapter synthesizes two independent, blind research investigations (**Arm A** and **Arm B**) audited adversarially against live primary sources and the pinned Goodfetch repository (`8422b1fd`) on **2026-12-08**.

### (a) High-Confidence Consensus Areas

Both blind arms independently converged on:
- **Core Governance Separation:** Separating acquisition (`robots.txt`), post-fetch usage/licensing, cryptographic identity/attestation, and payment/enforcement into distinct planes—and emphasizing that authentication ≠ authorization and HTTP `200 OK` proves transport delivery only.
- **IETF `webbotauth` Status & Live Interop Split:** Both independently pinpointed `draft-ietf-webbotauth-httpsig-protocol-01` (`2026-10-29`), expiration of `meunier-*-05` (`2026-09-03`), mandatory `sf-dictionary` `Signature-Agent` + `"signature-agent";key="..."` vs. Cloudflare's live `sf-string` requirement and `;key=` rejection, compound `(normalized_URL, keyid)` caching, strict no-redirect HTTPS discovery, and Appendix B `("@authority";req "content-digest")` proofs.
- **IETF `aipref` Vocabulary Drift:** Both independently identified `draft-ietf-aipref-vocab-08` (`2026-09-14`, no WG consensus, strictly `train-ai`/`ai-use`/`search`, no `bulk`/`tdm`/`genai`) and `draft-ietf-aipref-attach-05` (`2026-08-19`), and flagged Goodfetch's `use_signals.rs` `bulk` drift.
- **Privacy Pass Core Triad, Apple PAT & Chrome PST:** Both converged on RFC 9576–9578 (`0x0001` VOPRF, `0x0002` Blind RSA), `draft-ietf-privacypass-batched-tokens-10` reaching IESG Evaluation, Apple PAT `401` challenge-fallback behavior, and Chrome PST surviving Google's Privacy Sandbox rollback under "Continue to support."
- **HTTP `402` Ecosystem & Goodfetch Alignment:** Both independently converged on Cloudflare Pay Per Crawl (`crawler-price`/`crawler-exact-price`/`crawler-max-price`/`crawler-charged`, mandatory WBA coverage, lack of wire idempotency), x402 v2 (`PAYMENT-REQUIRED`/`PAYMENT-SIGNATURE`/`PAYMENT-RESPONSE`, `exact`/`upto` dual EIP-3009 + Permit2/`batch-settlement` incl. `cloudflare:402`/`auth-capture`), RSL 1.0 (`2025-12-10`), TollBit Fastly `302` redirect, Skyfire KYA, and Goodfetch's `request_signing.rs` directory-proof drift + `standard`-default ADR 0021 architecture.

### (b) Discrepancies Resolved via Live Primary-Source Verification (9 Conflicts)

| # | Topic | Arm A Claim | Arm B Claim | Live Primary-Source Verdict (2026-12-08) |
|---|---|---|---|---|
| **1** | **Google `robots.txt` `5xx`/`429` no-cache window** | Assumes no restrictions if no cached copy exists (inherited Oct repo pitfall) | Stops crawling during the 12 h–30 d window if no cached copy exists (`2026-12-04` manual) | **Arm B verified.** Live `robots-txt-spec` states verbatim: *"If there's no cached version available, Google stops crawling the site."* |
| **2** | **RFC 9309 normative strength (redirects & `Allow` ties)** | Stated crawlers "MUST" follow ≥5 redirects and `Allow` unconditionally wins ties | Qualified both as RFC `SHOULD` | **Arm B verified.** Live `rfc9309.txt` §2.3.1.2 uses `SHOULD` for following ≥5 redirects (`MUST` obey if reached within 5) and §2.2.2 uses `SHOULD` for equivalent `Allow` rules. |
| **3** | **Privacy Pass WG extensions (`arc-*`, `public-metadata`, `expiration`)** | Listed `arc-protocol-01` as active WG draft (`rev 2026-09-03`) and 3 extensions as "updated `2026-11-17`" | Cited only `batched-tokens-10` as active in IESG Evaluation | **Live API correction (neither arm had full picture; Arm A erred).** IETF Datatracker API confirms `arc-protocol-01` and `arc-crypto-01` **expired `2026-09-03` (`Dead WG Document`)**, and the other three **expired `2026-11-14`/`16`**; Arm A misread automated expiration timestamps as active revisions. |
| **4** | **AWS WAF Bot Control Regional WBA version** | Cited `Version_4.0`/`5.0` for CloudFront + Regional | Cited `Version_4.0` (CloudFront) and `Version_6.0` (Regional) | **Arm B verified.** AWS `2026-07-14` blog confirms Regional WBA shipped in **`Version_6.0`**. |
| **5** | **RSL 1.0 `<permits type="usage">` vocabulary** | Listed `{search, ai-train, ai-input, ai-all, all}` (omitted `ai-index`) | Listed `{ai-train, ai-input, ai-index, ai-all}` (omitted `all`, `search`) | **Both partial; merged from primary spec.** `rslstandard.org/rsl` §3.4.1.1 defines all six tokens: `all`, `ai-all`, `ai-train`, `ai-input`, `ai-index`, `search`. |
| **6** | **W3C TDMRep latest edition & archive status** | Cited only `CG-FINAL-tdmrep-20240510` | Flagged `2026-09-03` CG maintained text whose `CG-FINAL-tdmrep-20260903/` URL 404s | **Reconciled.** `w3.org/2022/tdmrep` resolves to `CG-FINAL-tdmrep-20240510/` (HTTP 200); `CG-FINAL-tdmrep-20260903/` returns 404 because the CG ReSpec file omits a fixed `publishDate` and auto-generates dynamic archive URLs. |
| **7** | **Cloudflare live WBA draft citation** | Cited `draft-meunier-web-bot-auth-architecture-02` | Referred broadly to earlier string-valued profile | **Refined from live Cloudflare docs.** Cloudflare cites both `draft-meunier-web-bot-auth-architecture-02` (signature protocol) and `draft-meunier-http-message-signatures-directory-03` (`Signature-Agent` `sf-string` & directory). |
| **8** | **Fastly Web Bot Auth verifier capability** | Grouped Fastly as evaluating Web Bot Auth alongside Cloudflare/AWS/Akamai | Reported `VERIFIED-BOT` is IP-ownership verification; customer WG `-01` verifier unverified | **Arm B verified.** Live `fastly.com/blog/ai-bot-cosplay` confirms `VERIFIED-BOT` is source-IP verification; general customer-available WG `-01` verification remains unverified. |
| **9** | **x402 v2 release vs. Linux Foundation transfer date** | Highlighted `2026-04-02` LF transition | Highlighted `2025-12-11` x402 v2 launch | **Both verified as sequential milestones.** Coinbase launched x402 v2 `2025-12-11` and transferred governance to the Linux Foundation `2026-04-02`. |

### (c) Verified Unique Findings Integrated from Each Arm

- **Integrated from Arm A (live-verified):** Cloudflare's `2026-11-02` **`content-use`** (`use=immediate|reference|full`) extension and Browser Run `/crawl` enforcement; `cloudflare/web-bot-auth` crate **`0.8.0`** (`2026-11-10`) and `main` branch **ML-DSA-44** post-quantum prototyping; *Reddit v. SerpApi* (`2026-07-31`, S.D.N.Y. `1:25-cv-08736`) DMCA §1201(a) MTD ruling; Goodfetch codebase catches in `docs/adr/0045` (stale individual-draft prose), `robots_txt.rs` (boolean-only `Content-Signal` dropping `use=*`), `proving-ground/src/payments.rs` & `facilitator.rs` (v1/v2 x402 hybrid JSON schema drift), and `x402-rs` crates.io staleness (`0.12.5`, `2026-01-21`); architectural and protocol Mermaid diagrams.
- **Integrated from Arm B (live-verified):** **`draft-kelley-aipref-training-preference-signal-01`** (`User-agent: __usage_ai-training`, `2026-11-16`) and the coordinated `2026-10-30` Google/Microsoft/OpenAI/Anthropic rollout schedules (plus Google Search Console's `2026-08-31` generative-features control and `2026-10-13` experimental WBA docs); IETF 127 minutes (`2026-11-16`/`18`) and December 2026 individual drafts (`draft-suresh-webbotauth-verification-outcome-03`, `draft-kunstmann-webbotauth-initiation-assertion-00`, `draft-skyfire-oauth-using-kyapay-tokens-03`); IANA 404 non-registration check for `application/http-message-signatures-directory+json`; Cloudflare's US-only Monetization Gateway scope and **Pay Per Use** (`2026-09-30`) third commercial surface; Anthropic's `Claude-User` disallow + `Crawl-delay` support and Common Crawl's IPv6 rDNS limit / Opt-Out Ledger; HUMAN Security demo vs. commercial trust-level separation; EU DSM/AI Act Art. 53(1)(c) + EC GPAI Code of Practice (`2026-12-07`) + N.D. Cal. `5:25-cv-10287` (`2026-11-19`); Goodfetch codebase catches in `use_signals.rs` (`Content-Usage` lowercasing violating RFC 9651 and missing `tdm-reservation: 0` override), `attempt.rs` (`paid: false`), `proving-ground/src/directory.rs` local-only scope, and `wording.toml` compliance. *(Browser version snapshots in Arm B—Firefox 162.0 and Chrome 158/159—were omitted from this governance chapter as out of domain scope for Domain 01.)*

### (d) Remaining Open / Unverified Items

Items unresolved in live primary sources on `2026-12-08` remain isolated in **Section 8**: Cloudflare's edge cutover date from `sf-string` to `-01` `sf-dictionary`; exhaustive non-Cloudflare WAF RFC 9421 parameter matrices and Fastly customer-facing `-01` support; IANA permanent assignment of `application/http-message-signatures-directory+json`; IETF `aipref` WG consensus and EU binding opt-out syntax selection; peer-reviewed late-2026 web adoption/compliance measurements; HTTP `402` commercial take rates and `x402-rs` line-by-line v2 parity; and non-Apple desktop hardware attestation beyond PAT.

---

[← Wiki Index](README.md) | [Domain 02 →](02-network-tls-quic-http-fingerprinting.md)
