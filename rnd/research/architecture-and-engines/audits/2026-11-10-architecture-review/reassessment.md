# Re-assessment of the review's plan and decisions

Written on 2026-11-10 at 12:20 UTC by the `arch-review` session, at the owner's request ("before drafting: re-assess"). `main` is at `21fe3ef3d`, unchanged since the report. Read-only as before: nothing was built or run, no tracked file and no issue was changed.

**What was checked.** The four decisions of `report.md` section 7 and the four packages of spec work proposed after it, each against the adopted ADRs it could touch and against the tracker searched by body, not only by title. Every statement below was read by me today unless it says otherwise.

## 1. What the report and the plan got wrong

### 1.1 A benchmark against the competitors is already decided and ticketed

- **ADR 0025** decides the V1 benchmark: families (HTTP crawl, rendered crawl, extraction, scripted actions, remote browser, AI, startup and binding overhead, the cost of each switchable control), three views of every figure, results verified by an oracle, network profiles of 0, 20, 100 and 300 ms, load at 1, 8, 64 and 256, declared claims with a minimum effect, a named competitor list, publication rules and a release rule. `docs/adr/0025-benchmark-per-verified-result-on-the-proving-ground.md:14-60`
- **Its tickets are open under spec #152,** all in the tracker's last milestone: #173 to #179 (`bench/`'s runner, statistics, three views, the release-gate decision, the reference host class, load runs, publication), #180 to #183 (competitor adapters: Crawlee, Scrapy, Scrapling, Firecrawl self-hosted; Spider and Colly; Playwright, Stagehand v4, agent-browser; Crawl4AI, Browser Use and others), #184 (Goodfetch's adapter, with default and matched rows), #185 to #189 (the campaigns, #186 being scripted actions and the Guard's measurements against Playwright), #147 (the release-candidate run) and #313 (the nightly Performance series). `gh issue list`, 2026-11-10.
- **Nothing of it is built:** `bench/` holds a `README.md` alone.
- **So these statements of the report are wrong:** section 5.4's "Colly, Firecrawl and every Collie competitor have no arm and no ticket today", and the plan's two new specs "Foxhound's comparison cells" and "Collie's comparison cells". What stays true: `just compare`, the tool the refactor's acceptances read, has no Collie scenario, and Collie has no measured figure.
- **The real question** is how the two tools relate. `just compare` (in `xtask`, ADRs 0134 and 0138, spec #2212) is the local matrix the refactor is judged on. `bench/` (ADR 0025) is the benchmark that may be published and that gates a release. ADR 0134 says of the second: "their competitor adapters may absorb the recipe" (`0134…md:94`). Spider, Crawlee and Scrapy would have an adapter in each.

### 1.2 Decision 1's recommended option is already a rule

ADR 0025, "Equal guarantees": "Where a competitor lacks a guarantee, Goodfetch appears twice: by default, with every control on, and matched, with the controls the competitor lacks switched off and marked as ADR 0023 requires" (`0025…md:45`); #184 builds it. The report's option (b), like-for-like pairs beside the default cell, is that rule under another name. What the owner decided on 2026-11-10 is narrower: which row carries #2176's and #2183's target (the default one). That is the question left.

### 1.3 Decision 2 misread what already blocks

- **A counted figure against a competitor already blocks a merge, by decision.** ADR 0134 as amended on 2026-11-01: "Foxhound's instruction ratio against Spider … is a counted figure. Its ceiling is set from #1577's tuned figure, and it blocks from that pull request" (`0134…md:132`). The register's row says the same (`TESTING.md:1475`). No amendment of ADR 0134 is needed for a counted row to fail a merge. What the report proposed is a value: 1.00 in place of "the tuned figure", which the owner sets at #1932.
- **A competitor's timed result blocking a publish was refused three times.** ADR 0025's release rule blocks on a correctness failure, or on a primary metric worse than the previous release by more than its declared effect (`0025…md:59`). #147's fourth criterion: "Competitor rows run alongside and never hold up the release". ADR 0134 rejected the comparison as a Live check because it "would hold the owner test on a competitor's result" (`0134…md:112`). The report's option (b) reverses these and did not say so.
- **Publication.** Only reference-class runs (dedicated bare metal) are published, and that host is declined while there is no revenue (ADR 0025 `:46-48`, ADR 0076). Every figure today is `local-controlled` and unpublished. The report did not say that "showing" leadership outside the project waits on this.

### 1.4 The first ticket correction re-argued two owner decisions

Report 6.2, item 1, proposed that #2243's Run state be a value the loop owns, with an attempt's outcome coming back through the `JoinSet`. #2243 already records the owner's decisions of 2026-11-07 and 2026-11-10: the actor with its mailbox, the 1 % test taken in that ticket against Spider's instructions a page, and the fallback if it fails ("admission moves onto the page's task over a shared visited set"). The test exists to settle exactly this. **Withdrawn as a correction.** What remains is a note for that ticket: if the test fails, the `JoinSet` return path is a second fallback that keeps one owner and no lock.

### 1.5 Three smaller ones

- **The rule proposed for feature specs exists.** `docs/agents/rollout-order.md:30`: "Features, each spec with the path check of `system-qualities`. A ticket that extends a Shared path waits for its path's gate ticket." ADR 0144 and its sweep ticket #2242 cover the `Existing code` lists.
- **Decision 4 is not a new decision.** ADR 0058 places the Client surfaces (the three SDKs, MCP, agent skills) right after the core, before browser automation and the AI operations. The owner picks each next spec (ADR 0136). Nothing here needs deciding before Features start.
- **The Firefox and WebKit promise has a ticket, #739,** and it names a seam: "The Playwright driver's connection is a second transport behind C1's seam", with the Guard hosted in a selector engine in Playwright's utility world. Draft ADR B puts the seam above CDP instead and does not cite #739. The two differ, and 44 files of `goodfetch-page` send CDP commands that Playwright's driver does not speak.

## 2. What is new

**The default cell will be bound by Politeness.** `politeness.domain.delay` and `politeness.domain.concurrency` have no default today: "None by default until the fetch tiers set ADR 0086's default of 1 s" (`crates/goodfetch-protocol/src/foxhound/settings.rs:219-236`). #1499, open, builds it: "A crawl with nothing set obeys robots.txt, keeps one request in flight per domain and at least one second between starts". Scenario 1's site is one domain (`xtask/src/compare/matrix.rs:70`). Once #1499 lands, the cell the owner chose on 2026-11-10 for "at least Spider" reads about one page a second, whatever the engine costs. With the browser page per HTTP hop under `auto` and the tree per document under learning (`verified.md`, "The default crawl's path"), that makes three defaults that change what the cell measures.

## 3. What stands

- **The answer:** no deep rework; the six refactor specs aim right; by their own figures they reach one of their three bars.
- **The reworks N1 to N9,** with N2's interface half now a question against #739, and each still to be checked against the tracker by body when its ADR or ticket is written.
- **The base measurement:** no figure exists at today's `main`.
- **N7,** learning's unbounded evidence, read and not run.
- **Ticket corrections 2 to 8** of report 6.2.
- **The order** of report 6.3, where N2's place before spec #1838's CDP tickets and spec #2139 moves two steps the owner ordered on 2026-11-06.

## 4. What needs the owner before any drafting

Three grillings, each in a linked session, each with its brief in `grilling/`:

| Session | Decides | Brief |
|---|---|---|
| Measurement and gates | how `just compare` and `bench/` relate and what comes forward; which row carries a bar; the ratio's ceiling; whether a competitor's row may block; Collie's base | `grilling/g1-measurement-and-gates.md` |
| A Run's services | draft ADR A; the place of N1, N3, N4, N5; N7's bound | `grilling/g2-run-services.md` |
| Session and Page owners | draft ADR B against #739, ADR 0019 and ADR 0143; N6 and N8; the order of the browser steps | `grilling/g3-page-and-session-owners.md` |

No grilling is needed for the feature specs (1.5) or for the small reworks N9a to N9c.

## 5. What this says about the report

Its "no ticket covers it" rested on title and phrase searches, as its section 8 said. Section 1.1 shows the cost of that: a whole decided area was missed. The report's code findings were read in the code and are not affected. Its sections 5.3, 5.4 and 7 (Decisions 1, 2 and 4) and item 1 of 6.2 are superseded by this file.
