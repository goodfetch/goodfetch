# Market, Positioning, and Cloud Research

Domain index for market demand, go-to-market positioning, product packaging, hosted cloud architecture and economics, and hybrid bursting. Research notes in `rnd/` are desk evidence and analysis for design decisions, not adopted specifications (see `docs/adr/` for adopted decisions).

## Contents

### 1. Hybrid Burst (`hybrid-burst/`, 2026-10-24)

Analysis of local-first Foxhound/Collie runs overflowing automatically to remote capacity (Goodfetch Cloud, bring-your-own-cloud, or peer machines) up to 10M browser-rendered URLs/hour.

| File | Description |
| --- | --- |
| [hybrid-burst/README.md](hybrid-burst/README.md) | Synthesis: physical budget for 10M pages/hour, overflow architecture, feasibility, and differentiation |
| [hybrid-burst/precedents.md](hybrid-burst/precedents.md) | Survey of hybrid and burst precedents (local orchestrator + remote capacity) |
| [hybrid-burst/vendor-capacity.md](hybrid-burst/vendor-capacity.md) | Survey of remote browser and crawl vendor concurrency ceilings, creation rates, and batch endpoints |

### 2. GTM & Launch Marketing (`gtm-marketing-2026-10-23/`, 2026-10-23)

Go-to-market positioning, competitive snapshot, challenger playbooks, and developer launch channels built on the 421-signal market demand track.

| File | Description |
| --- | --- |
| [gtm-marketing-2026-10-23/2026-10-23-marketing-angles.md](gtm-marketing-2026-10-23/2026-10-23-marketing-angles.md) | Synthesis: positioning angles to win users from Scrapy, Crawlee, Spider, and adjacent stacks |
| [gtm-marketing-2026-10-23/competitors-oct-2026.md](gtm-marketing-2026-10-23/competitors-oct-2026.md) | Oct 2026 landscape snapshot: stars, releases, licenses, funding, taglines, and user complaints |
| [gtm-marketing-2026-10-23/challenger-playbooks.md](gtm-marketing-2026-10-23/challenger-playbooks.md) | How 13 developer tools won users from incumbents and what tactics backfired |
| [gtm-marketing-2026-10-23/market-timing-channels.md](gtm-marketing-2026-10-23/market-timing-channels.md) | 2025–2026 industry shifts (Cloudflare, IETF drafts, lawsuits, EU AI Act, funding) and developer channels |

### 3. Product Packaging, Docs Positioning & Hosted Executables (2026-10-14 to 2026-10-15)

Primary-source studies promoted from `research/*` branches covering two-product naming/distribution, documentation architecture, and hosted browser/engine executables.

| File | Description |
| --- | --- |
| [2026-10-15-hosted-executables.md](2026-10-15-hosted-executables.md) | Executables beside a remote browser, per-run container images, and version-skew handling across comparable tools |
| [2026-10-15-docs-positioning.md](2026-10-15-docs-positioning.md) | Presenting two Products in one docs site, competitor migration guides, Docusaurus/llms.txt/prose checks, and stealth wording |
| [2026-10-14-product-packaging-and-names.md](2026-10-14-product-packaging-and-names.md) | Multi-product naming, packaging, versioning, registry availability, and trademark lookups for Collie and Foxhound |

### 4. Goodfetch Cloud Architecture & Economics (`cloud-economics/`, 2026-10-12 to 2026-10-14)

Full architecture, unit-economics model, AWS/provider pricing, input COGS, and revenue scenarios for Goodfetch Cloud ("sell operations, not browser-hours, from AWS").

| File | Description |
| --- | --- |
| [cloud-economics/2026-10-14-goodfetch-cloud-architecture-and-economics.md](cloud-economics/2026-10-14-goodfetch-cloud-architecture-and-economics.md) | Main report: cloud architecture, isolation, pricing model, unit economics, and 36-month funnel scenarios |
| [cloud-economics/notes/aws_platform_networking_billing_policy.md](cloud-economics/notes/aws_platform_networking_billing_policy.md) | AWS platform layer: storage, front door, egress/networking, IP reputation, metering, observability, and policy |
| [cloud-economics/notes/aws_price_sheet.md](cloud-economics/notes/aws_price_sheet.md) | AWS list prices in `us-east-1`, `eu-west-1`, and `eu-west-3` (checked 2026-10-12) |
| [cloud-economics/notes/aws_runtime_compute_isolation.md](cloud-economics/notes/aws_runtime_compute_isolation.md) | AWS runtime compute, multi-tenant isolation, and orchestration options |
| [cloud-economics/notes/business_models_and_financials.md](cloud-economics/notes/business_models_and_financials.md) | Business models, monetization structures, and financial benchmarks |
| [cloud-economics/notes/competitor_cloud_architectures.md](cloud-economics/notes/competitor_cloud_architectures.md) | How commercial scraping, crawling, hosted-browser, and browser-agent clouds are built and operated |
| [cloud-economics/notes/input_costs_proxies_captchas_llm.md](cloud-economics/notes/input_costs_proxies_captchas_llm.md) | Input COGS: proxies, CAPTCHA/challenge solving, LLM tokens, and search queries |
| [cloud-economics/notes/open_source_cloud_layers.md](cloud-economics/notes/open_source_cloud_layers.md) | Open-source cloud/platform layers and reusable building blocks for AWS |
| [cloud-economics/notes/pricing_hosted_browsers_and_agents.md](cloud-economics/notes/pricing_hosted_browsers_and_agents.md) | Market pricing of hosted browsers and AI browser agents (Oct 2026) |
| [cloud-economics/notes/pricing_scraping_apis_and_actor_platforms.md](cloud-economics/notes/pricing_scraping_apis_and_actor_platforms.md) | Market pricing of scraping/crawling/extraction APIs and actor platforms (Oct 2026) |
| [cloud-economics/notes/provider_alternatives_vs_aws.md](cloud-economics/notes/provider_alternatives_vs_aws.md) | Cloud and bare-metal provider alternatives compared against AWS |
| [cloud-economics/notes/unit_economics_and_revenue_model.md](cloud-economics/notes/unit_economics_and_revenue_model.md) | Unit economics, gross margins, and revenue scenarios (model of 2026-10-12) |
| [cloud-economics/notes/unit_economics_model.py](cloud-economics/notes/unit_economics_model.py) | Executable Python cost and revenue model backing the report and economics note |
| [cloud-economics/notes/workload_resource_profiles.md](cloud-economics/notes/workload_resource_profiles.md) | Workload resource profiles: headless browsers, HTTP crawling, bandwidth per page, and AI agent tokens |

### 5. Market Demand — 421 Signals (`demand-421-signals/`, frozen 2026-10-08)

Coded corpus of 421 public user signals across crawling, scraping, and browser automation, paired with pain rankings, segment analyses, pricing evidence, and interview kits.

| File | Description |
| --- | --- |
| [demand-421-signals/README.md](demand-421-signals/README.md) | Track synthesis for the decision register, coverage summary, and gaps |
| [demand-421-signals/corpus.jsonl](demand-421-signals/corpus.jsonl) | Coded dataset of 421 sourced public demand signals (JSONL) |
| [demand-421-signals/codebook.md](demand-421-signals/codebook.md) | Codebook and coding protocol for the 421-signal corpus |
| [demand-421-signals/pains-ranking.md](demand-421-signals/pains-ranking.md) | Ranked user pains by raw count and weighted score |
| [demand-421-signals/segments-and-needs.md](demand-421-signals/segments-and-needs.md) | User segments, emerging agent workflows, and buyer requirements |
| [demand-421-signals/pricing-signals.md](demand-421-signals/pricing-signals.md) | Observed budgets, accepted/rejected pricing units, and billing complaints |
| [demand-421-signals/competitors-strengths-gaps.md](demand-421-signals/competitors-strengths-gaps.md) | What users praise, criticize, and switch away from across competitors |
| [demand-421-signals/interview-guide.md](demand-421-signals/interview-guide.md) | Jobs-to-be-Done "switch" customer interview guide |
| [demand-421-signals/pricing-questionnaire.md](demand-421-signals/pricing-questionnaire.md) | Van Westendorp and Gabor-Granger pricing questionnaire |
| [demand-421-signals/recruitment.md](demand-421-signals/recruitment.md) | Customer interview recruitment plan and channels |

### 6. Historical Archive (`archive/`, 2026-10-07)

Initial October 7 exploratory studies preserved for historical context.

| File | Description |
| --- | --- |
| [archive/2026-10-07-direction-goodfetch.md](archive/2026-10-07-direction-goodfetch.md) | Initial market research and recommended product direction |
| [archive/2026-10-07-product-platform-options.md](archive/2026-10-07-product-platform-options.md) | Early platform surfaces and product-boundary proposals |
| [archive/2026-10-07-reddit-evidence-followup.md](archive/2026-10-07-reddit-evidence-followup.md) | Verification of Reddit testimonies for Stagehand, Crawlee, and Spider-rs |
