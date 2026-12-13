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

## Declined: paid options

Goodfetch spends nothing (ADR 0076), so the vendors that only a paid plan
gives stay off:

- Cloudflare's bot score, which needs Bot Management (Enterprise).
- AWS WAF Bot Control, billed per request.
- BotID's Deep Analysis, which needs Vercel Pro. The basic mode above is free.
