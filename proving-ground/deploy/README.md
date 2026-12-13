# The online copy's deployment

The code that deploys the Proving ground's online copy (#168; ADRs 0025, 0032
and 0076) to `challenges.goodfetch.dev`. It is public so anyone can read what
the copy runs and how it is set up.

## What deploys, and when

The `proving ground online` workflow (`.github/workflows/proving-ground-online.yml`)
starts on the push of a release tag (`vX.Y.Z` or `vX.Y.Z-rc.N`). Its one job
runs under the protected `proving-ground-online` environment, so it waits for
the owner's approval and reads the keys from that environment's secrets. It
builds the Proving ground at the tag and runs `deploy.sh`, which:

- ships the copy, `online.toml`, cloudflared and, with an `[anubis]` section,
  Anubis (each pinned and checked by SHA-256), their systemd units and the
  secrets `online.toml` names to the host over SSH, then restarts the services
  and checks the copy answers;
- with a `[botid]` section, deploys `botid/` to Vercel.

On the host:

- `goodfetch-proving-ground.service` serves the copy on `127.0.0.1:8920`.
- `goodfetch-anubis.service` serves Anubis on `127.0.0.1:8923`, in front of
  the copy's `/anubis`.
- `goodfetch-cloudflared.service` runs the Cloudflare Tunnel that brings
  `challenges.goodfetch.dev` and `cap.goodfetch.dev` to loopback services
  (`cloudflared.yml`). The host opens no inbound port but SSH.

## Multi-subdomain DNS and tunnel posture

The `goodfetch.dev` Cloudflare Free zone separates proxied tunnel hostnames from
DNS-Only edge subdomains so no vendor's proxy interferes with another vendor's
verdicts:

- **Cloudflare-proxied (orange-cloud via Cloudflare Free Tunnel in `cloudflared.yml`):**
  - `challenges.goodfetch.dev`: routes `/anubis` and `/.within.website/` through
    loopback Anubis (`127.0.0.1:8923`) and all other paths to the online copy
    (`127.0.0.1:8920`) with `Host: challenges.test`.
  - `cap.goodfetch.dev`: routes through the tunnel to the loopback Cap service
    (`127.0.0.1:8924`). If `capd` is offloaded to Cloudflare Workers Free under
    `#4591`, bind `cap.goodfetch.dev` as a Workers Custom Domain on the same
    zone instead.
  - **Cloudflare Free Bot Fight Mode MUST be strictly OFF** on the
    `goodfetch.dev` zone (`Security > Bots`). Keeping it disabled ensures
    Cloudflare's free bot heuristics never alter or contaminate verdicts for
    Turnstile, Anubis, Cap, or other hosted targets.
- **DNS-Only (gray-cloud CNAMEs — never proxied through Cloudflare and excluded from `cloudflared.yml`):**
  - `botid.goodfetch.dev`: points directly to Vercel so Cloudflare never
    intercepts Vercel's TLS or edge signals. Its serverless verifier forwards
    verdicts to the online copy with `x-proving-ground-edge` and its task
    starts on its per-vendor edge origin (`origin = "https://botid.goodfetch.dev"`).
  - `aws.challenges.goodfetch.dev` (reserved for future Tier B AWS WAF Bot
    Control if ever approved): must likewise stay DNS-Only so Cloudflare never
    sits in front of AWS WAF, forwarding verdicts via `x-proving-ground-edge`.

Every secret goes to a file of mode 600 under `/etc/goodfetch-proving-ground`
and never to the log. A secret may hold only `A-Z a-z 0-9 . _ ~ + / = -`.

`online.toml` turns on only the vendors that need no vendor account: ALTCHA,
Anubis and Klaro.

## The owner's one-time setup

1. **The host.** Any Ubuntu 24.04 (or later) machine with systemd, `curl` and
   root SSH by key. Put its `known_hosts` line and a deploy key in the
   secrets below.
2. **The tunnel and DNS.** On a machine logged in to the `goodfetch.dev` zone's
   Cloudflare account (free plan):
   - verify **Cloudflare Free Bot Fight Mode is OFF** on the `goodfetch.dev` zone;
   - run `cloudflared tunnel create proving-ground`,
     `cloudflared tunnel route dns proving-ground challenges.goodfetch.dev`, and
     `cloudflared tunnel route dns proving-ground cap.goodfetch.dev`;
   - keep `botid.goodfetch.dev` (and any future `aws.challenges.goodfetch.dev`)
     as **DNS-Only (gray-cloud)** CNAMEs outside the tunnel.
   The credentials file that the first command writes is the
   `PROVING_GROUND_TUNNEL_CREDENTIALS` secret.
3. **The environment.** In the repository's settings, create the environment
   `proving-ground-online`. Make the owner its required reviewer, and allow
   only the tags `v*` to deploy. Add the secrets:

   | Secret | Value |
   |---|---|
   | `PROVING_GROUND_DEPLOY_HOST` | `root@<host>` |
   | `PROVING_GROUND_DEPLOY_SSH_KEY` | the deploy key's private half |
   | `PROVING_GROUND_DEPLOY_KNOWN_HOSTS` | the host's `known_hosts` line |
   | `PROVING_GROUND_TUNNEL_CREDENTIALS` | the tunnel's credentials file |
   | `PROVING_GROUND_ALTCHA_KEY` | `openssl rand -hex 32` |
   | `PROVING_GROUND_ANUBIS_HS512_SECRET` | `openssl rand -hex 32`; Anubis refuses a key shorter than 64 characters |

This file is the text that records these settings (`AGENTS.md`, Merging): a
change to them amends it in the same pull request.

## Turning on a vendor that needs an account

Each Tier A1 vendor below runs at `$0` on its free tier. Uncomment its stanza in
`online.toml` (the sections and their fields are in `src/online.rs` and
`src/online/config.rs`), and store its secret in the protected
`proving-ground-online` GitHub environment under the exact `secret_env` name
(every secret name below is wired in `.github/workflows/proving-ground-online.yml`
and allowlisted in `ci/secrets.toml`):

- **Cloudflare Turnstile (Free):** Create a production widget for
  `challenges.goodfetch.dev`, add `[turnstile]` with its real production
  `site_key` (`0x4...`) and `secret_env = "PROVING_GROUND_TURNSTILE_SECRET"`.
  Startup (`Online::new`) refuses Cloudflare's dummy test keys and dummy test
  secrets (`1x...`, `2x...`, `3x...`) whenever Turnstile targets Cloudflare's
  real verification endpoint so test keys can never ship to production.
  ```toml
  [turnstile]
  site_key = "0x4AAAAAAA..."
  secret_env = "PROVING_GROUND_TURNSTILE_SECRET"
  ```
- **Google reCAPTCHA Essentials (Free, 10,000 assessments/month org-wide, no credit card):**
  Create a GCP project and a reCAPTCHA Essentials key for
  `challenges.goodfetch.dev` (`SCORE` or `CHECKBOX`), plus a restricted GCP API
  key authorized for `recaptchaenterprise.googleapis.com` (`CreateAssessment`),
  stored in `PROVING_GROUND_RECAPTCHA_SECRET`. Quota exhaustion (`429` or
  `RESOURCE_EXHAUSTED`) records an `inconclusive` (`out_of_quota`) verdict fail-closed.
  ```toml
  [recaptcha]
  site_key = "6Lc..."
  project_id = "<gcp-project-id>"
  secret_env = "PROVING_GROUND_RECAPTCHA_SECRET"
  mode = "score" # or "checkbox" (omit min_score in checkbox mode)
  min_score = 0.5
  expected_action = "proving_ground_verify"
  ```
- **Vercel BotID Basic (Hobby Free — pre-release non-commercial evaluation only):**
  Create a Vercel Hobby project bound to DNS-Only (gray-cloud)
  `botid.goodfetch.dev` with BotID Basic enabled. Add `[edge]`
  (`PROVING_GROUND_EDGE_SECRET`, `openssl rand -hex 32`) and `[botid]` with
  `origin = "https://botid.goodfetch.dev"`, plus `VERCEL_TOKEN`, `VERCEL_ORG_ID`,
  and `VERCEL_PROJECT_ID`. `deploy.sh` then deploys `botid/` (`botid` `1.5.14`),
  whose serverless function asks BotID about the request and forwards its
  verdict (`human`, `verified_bot`, `bot`, or `bypassed`) to the copy's
  `/botid/verify` preserving `?trial=<id>`. Vercel Hobby terms restrict usage to
  non-commercial pre-release evaluation; move to Vercel Pro before commercial use.
  ```toml
  [edge]
  secret_env = "PROVING_GROUND_EDGE_SECRET"

  [botid]
  origin = "https://botid.goodfetch.dev"
  ```
- **hCaptcha Basic (Free, low-rate — Human pause and Block detection QA only):**
  Create a free site key for `challenges.goodfetch.dev` and store its secret in
  `PROVING_GROUND_HCAPTCHA_SECRET`. `[hcaptcha]` enforces `usage = "qa_only"`
  (the default; any automated-benchmark value is refused at startup), and its
  `challenges/3` task description marks it strictly for Human pause and Block
  detection QA only — never run automated benchmark loops against hCaptcha Basic
  and never publish hCaptcha pass rates.
  ```toml
  [hcaptcha]
  site_key = "<hcaptcha-site-key>"
  secret_env = "PROVING_GROUND_HCAPTCHA_SECRET"
  usage = "qa_only"
  ```
- **OneTrust**, **Cookiebot** and **CookieYes**: a banner for the domain, then
  its `domain_script`, `cbid` or `client_id`. They need no secret.
- **Cap**: the copy can judge it and `cloudflared.yml` already reserves
  `cap.goodfetch.dev` (`127.0.0.1:8924`), while standalone Cap / `capd` Workers
  deployment is tracked under `#4591`.

### Tier A2 `$0` commercial and edge adapters

Three additional `$0` adapters append strictly after existing `challenges`
ordinals (`challenges/14`–`challenges/16`), preserve `?trial=<id>` through the
bounded-LRU verdict store, and clear cleanly on `Online::reset()`:

- **Castle.io Free (`challenges/14`, `1,000` `/v1/filter` calls/month, no credit card — internal Rung-2 telemetry only):**
  Create a Castle Free app, add `[castle]` with its `publishable_key` and
  `secret_env = "PROVING_GROUND_CASTLE_SECRET"` (sent via HTTP Basic auth
  `:<secret>`). `telemetry_only` defaults to `true` and cannot be set to
  `false`. Quota exhaustion (`429`/`402`) records `inconclusive`
  (`out_of_quota`). Castle scores stay strictly internal Rung-2 telemetry and
  are never published.
  ```toml
  [castle]
  publishable_key = "pk_..."
  secret_env = "PROVING_GROUND_CASTLE_SECRET"
  # max_risk_score = 0.5
  telemetry_only = true
  ```
- **Cloudflare Free AI Labyrinth (`challenges/15`, zero secrets):**
  Enable Cloudflare Free AI Labyrinth on `challenges.goodfetch.dev`
  (`Security > Settings > Bot traffic > AI Labyrinth`) and add an empty
  `[ai_labyrinth]` section. `/ai_labyrinth` pairs a visible completion form
  (`/ai_labyrinth/verify`) with a hidden `rel="nofollow"` decoy trap link
  (`/ai_labyrinth/trap`); visiting the trap before or after verification records
  a sticky `failed` (`entered_labyrinth`) verdict for that trial until
  `Online::reset()`.
  ```toml
  [ai_labyrinth]
  ```
- **Optional — Friendly Captcha v2 Free (`challenges/16`, `1,000` verifications/month — pre-release non-commercial evaluation only):**
  If desired during pre-release evaluation, add `[friendly_captcha]` with its
  `site_key` and `secret_env = "PROVING_GROUND_FRIENDLY_CAPTCHA_SECRET"` (sent
  in `X-API-Key` to Friendly Captcha v2 `siteverify`). Disable or upgrade before
  commercial GA.
  ```toml
  [friendly_captcha]
  site_key = "FCM..."
  secret_env = "PROVING_GROUND_FRIENDLY_CAPTCHA_SECRET"
  ```

## Factual verdict publication rules (ADRs 0025, 0076, and 0150)

Public reports derived from the Proving ground online copy follow strict
factual-verdict governance:

- **Owned Proving ground domains only:** Publish verdict tables strictly from
  runs executed against Goodfetch-owned Proving ground domains
  (`challenges.goodfetch.dev`, `botid.goodfetch.dev`, `cap.goodfetch.dev`),
  carrying verified counts, false-success counts, inconclusive counts, and
  `HostIdentity` per ADR 0025.
- **Strict per-vendor publication exclusions:**
  - `Castle.io Free` verdicts and risk scores remain **internal Rung-2 telemetry
    only** and are never published.
  - `hCaptcha Basic` remains **Human pause and Block detection QA only** and
    never appears in published pass-rate tables.
- **ADR 0150 wording and Product page boundary:** Product stealth documentation
  never publishes pass or success rates against named defenses and never uses
  any ADR 0150 disallowed wording family (enforced across documentation by
  `xtask wording`).

## Declined & unmeasured vendor register (ADR 0076)

Goodfetch has zero revenue and spends nothing beyond owner-approved items in
ADR 0076. The following vendors are explicitly declined or unmeasured:

### Declined `$0` and commercial candidates

- **DDoS-Guard dCAPTCHA Free:** Declined due to fail-open verification
  architecture and geopolitical/GDPR compliance risk.
- **Fingerprint.com (commercial):** Declined because its terms of service
  explicitly prohibit benchmarking. Rung 1 relies on MIT-licensed
  `FingerprintJS` under `#4591` instead.

### Unmeasured Enterprise vendor list (ADR 0076)

While Goodfetch has zero revenue, paid Enterprise bot-management contracts stay
declined and unmeasured on Rung 2:

- Cloudflare Bot Management (Enterprise bot score)
- DataDome
- Akamai Bot Manager
- HUMAN Security
- F5 Shape / Shape Security
- Imperva
- PerimeterX

Coverage for these categories relies on local Rung-1 stand-ins and Block
detection fixtures rather than paid Enterprise contracts.

## Tier B single-switch readiness (declined today under ADR 0076)

Both Tier B paid targets below remain **declined today at `$0` under ADR 0076**
and MUST NOT be enabled or billed without explicit owner budget authorization.
The runtime code already supports both with zero Rust or serverless rewrites if
the owner later approves spend:

- **Vercel Pro (`$20/mo` -> BotID Deep Analysis / real Kasada ML):**
  Zero Rust or serverless code changes. Upgrade the existing
  `botid.goodfetch.dev` Vercel project from Hobby to Pro and toggle BotID Deep
  Analysis on; `botid/api/verify.js` already forwards `human`, `verified_bot`,
  `bot`, and `bypassed` verdicts with `?trial=<id>` to the online copy.
- **AWS WAF Bot Control (post-`2027-02-01` `$0.01/hr` pricing on DNS-Only `aws.challenges.goodfetch.dev`):**
  Zero Rust code changes. Attach CloudFront/ALB + AWS WAF Bot Control inserting
  `x-amzn-waf-bot-control` and `x-proving-ground-edge`, point DNS-Only
  (gray-cloud) `aws.challenges.goodfetch.dev` at it (never proxied through
  Cloudflare), and enable `[aws_waf]` in `online.toml` to feed `#4604`'s
  existing label classifier:
  ```toml
  [edge]
  secret_env = "PROVING_GROUND_EDGE_SECRET"

  [aws_waf]
  origin = "https://aws.challenges.goodfetch.dev"
  ```

## Dual-architecture (`linux-amd64` and `linux-arm64`) deployment (`#4628` / `#4640`)

Both `.github/workflows/proving-ground-online.yml` and `deploy.sh` parameterize
the target architecture via `PROVING_GROUND_DEPLOY_ARCH` (`amd64` default, or
`arm64` / `aarch64` for `$0` Oracle Cloud Always Free `VM.Standard.A1.Flex`
hosts with 2 OCPUs / 12 GiB RAM):

- Every downloaded release archive (`cloudflared`, `anubis`, `crowdsec`, and
  arch-independent `owasp-crs`) is verified against explicit per-architecture
  pinned SHA-256 digests in `deploy.sh`.
- Compiled binaries (`goodfetch-proving-ground`, `go-away`, `xcaddy`, `iocaine`,
  `hellpot`, and `arm64` `crowdsec` / `cscli`) build for the matching target
  (`x86_64-unknown-linux-gnu` / `GOARCH=amd64` or `aarch64-unknown-linux-gnu` /
  `GOARCH=arm64`).

## Self-hosted Rung 2 services and RAM-gated isolated BunkerWeb (`AGPL-3.0`)

All self-hosted Rung 2 services listen strictly on `127.0.0.1` loopback behind
`cloudflared` and authenticate forwarded verdicts with `[edge]`
(`x-proving-ground-edge`):

- **GoAway v0.7.0** (`127.0.0.1:8925`, `DynamicUser=yes`): CEL challenge proxy
  (`js-pow-sha256`, `meta-refresh`, `http-cookie`) for `/goaway`.
- **Single `xcaddy` bundle** (`127.0.0.1:8926`, `DynamicUser=yes`): combines
  `coraza-caddy@v2.6.2` + OWASP CRS `v4.31.0` (`/coraza`), `Cerberus@v0.5.0`
  (`/cerberus`), `caddy-defender@v0.10.2` (`/caddy_defender`), and the
  `caddy-crowdsec-bouncer@v0.15.1` AppSec bouncer (`/crowdsec`).
- **Iocaine v3.6.0** (`127.0.0.1:8927`, `DynamicUser=yes`) and **HellPot
  v0.5.4** (`127.0.0.1:8928`, `DynamicUser=yes`): Markov labyrinth and
  slow-drip HTTP stream tarpit on `/iocaine/trap/*` and `/hellpot/trap/*`,
  graded server-side for request/byte/duration budgets and trap recognition.
- **CrowdSec v1.8.3** (`127.0.0.1:8080` LAPI, `127.0.0.1:7422` AppSec): runs
  strictly locally with confined `/etc/crowdsec` and `/var/lib/crowdsec` paths
  and zero external CAPI telemetry.
- **Optional BunkerWeb v1.6.19 (`AGPL-3.0`, `127.0.0.1:8930`):**
  - Strictly RAM-gated by `deploy.sh`: **>= 8 GiB RAM recommended**, **>= 4 GiB
    RAM with swap configured** hard fail-closed floor. Hosts with 1–2 GiB RAM
    (or under 8 GiB without swap) are refused before starting any container.
  - Runs exclusively as an isolated, unmodified rootless Podman AIO container
    (`bunkerity/bunkerweb-all-in-one:1.6.19`, UID 101,
    `USE_MODSECURITY_GLOBAL_CRS=yes`, `SERVICE_UI=no`, `SERVICE_API=no`,
    `USE_REDIS=no`). It never installs or modifies host `nginx` and never links
    `AGPL-3.0` code into Goodfetch (ADR 0018).

## Unconditional exclusions (ADR 0018 and patent boundaries)

The following components are unconditionally excluded from the Proving ground
stack and deployment configuration:

- **SafeLine** — excluded.
- **Private Captcha** (`PolyForm-Noncommercial-1.0.0`) — excluded under ADR 0018
  (non-OSI source-available license).
- **JA4+ algorithms beyond BSD-3 JA4** (`FoxIO License 1.1` / `EP 4 721 364 A1`)
  — excluded; only BSD-3 JA4 is permitted.
