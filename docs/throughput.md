---
title: Throughput
description: Every step a crawl takes on each page, which ones a crawl can switch off, what each costs, and how to compare settings on the same work.
products: [foxhound]
---

# Throughput

This guide is for a person who wants a Goodfetch Foxhound crawl to fetch as many pages a second as it can. Each step a crawl takes on a page is either **needed** for the result, or a **feature**. Turning off one feature can still leave another reader of the same data. For example, a Revisit policy can need a Page signature even with Frontier learning off (ADR 0138). A feature switched off is recorded in the Audit log and listed in the run's `weakened`, and the Run report's warnings say which result it leaves empty.

## The steps of a page

The table groups costs by feature for a code-free HTTP crawl. It records earlier measurements on B1's 16-page site, per page unless stated otherwise. Use the Quality register for current counts and limits.

For a page that needs all these readers, the engine reads the original links and fields first. A format can then read a cleaned copy before the Page signature consumes the served tree. A Revisit policy can still need that signature when learning is off.

The per-feature instruction cost of these defaults is measured by `just bench ablation --product foxhound --mode counted` (or `--mode both` alongside wall time): it runs two-point Callgrind (`N1` and `N2` pages) and DHAT on `article.localhost` over the minimal HTTP `core` (all optional features off, `run_state.durability: off`, in-process), 12 single-feature toggles — including `+robots_txt`, `+learning`, `+provenance`, `+records`, `+block_classification`, `+filter_lists`, Politeness, Durability, and `+attached_ipc` — and the full `default` profile, reporting each toggle's total and marginal instruction delta (`delta_total_ir`, `delta_marginal_ir`) against `core`. Use `just bench compare` for wall-time competitive comparisons across scenarios rather than per-feature Callgrind deltas.

| Step | Class | Switched off by | Cost on, and off |
|---|---|---|---|
| Fetch the request, follow its redirects and refresh stubs, decode the document | needed | — | one request per page, and one per hop (`fetch.redirect.max`, `fetch.refresh.max_delay` bound them) |
| Check the address against the egress policy | needed | — | no counted work |
| Read the origin's robots.txt and obey it | feature | `site_preferences.respect_robots_txt: false`, with `site_preferences.mark_robots_txt_ignored` off, its default | 4 robots.txt parses per origin and 0.211 reads of the shared copy per request, against 0 and 0 |
| Choose which site's request goes next | feature | `crawl.domain_order: round_robin` | no counted work either way: each admission takes the first key of one index of the keys with a request waiting, by requests in flight and then turn at `fewest_in_flight`, its default, and by turn alone at `round_robin`; B1 runs both (its cell `round_robin`) |
| Bound fetched bodies waiting for analysis | feature | `crawl.analysis.max_pending_bytes: null` | no counted work either way: each admission reads one atomic byte count of the Run, 16 MiB by default under `crawl.analysis.budget_scope: waiting` (requests already in flight still finish, so a Run under `waiting` can hold at most the bodies its attempts in flight hold together, each at most `network.max_body_size`; `all_bodies` lowers that bound to the budget by counting each committed body at `network.max_body_size` until its fetch completes; a body a browser hands over is in the engine before it is judged and is not counted until then, whereas the engine's own HTTP client stops a body at the limit); B1 runs both (its cell `analysis_budget_off`) |
| Wait for the domain's Politeness Permit | feature | no `politeness.domain.concurrency`, delay 0, no `politeness.domain.rate`, robots.txt off | 4.938 Politeness file transactions per attempt and 16.474 opens per Permit, against 0 and 0; with `politeness.delegation`, its default, a key no other engine of the user uses takes its Permits from memory, with no transaction on the Politeness file (ADR 0142) |
| Judge the AI-use signals | feature | `site_preferences.respect_use_signals: false`, its default | the page's body is read for them only while they are applied |
| Read the document for a Block cause | feature | `fetch.block_classification: false` | 1 document read by the Block classification rules per page, against 0 |
| Judge the Page check | feature | no `session.page_check`, its default | none without one |
| Sign the page and learn URL rules | feature | `frontier.learning: false` | 1 parse and 1 readability run per page, against 0 and 0: with learning off, a page whose readers need no tree is read in one streaming pass |
| Read the page's links, when the crawl follows them | needed | `extraction.follow: none` | 1 links batch per page: 2 glob compilations with a Scope that names globs, 0 without |
| Check for an exact duplicate | needed | — | no counted work |
| Clean the page up and read its formats | feature | `extraction.formats: {}` | none with no format asked: the demand plan runs no clean-up (ADR 0138); a format asked reads the page's one tree, and `extraction.removal_share: exact` adds one more main-content step for the share of text the clean-up removed; the step tries a page that yields under 500 characters up to four times at `extraction.readability: retry`, its default, against once at `single_attempt`, within one readability run either way |
| Remove the page's ads, trackers and annoyances | feature | `filter_lists.ads`, `.trackers` and `.annoyances` all `false` | 1 rule an element is matched against per page on B4's article site (688 before issue 2191 filed attribute rules by their value), about 0.89 M instructions per page beneath the removal, and the version's generic set built once per loaded version, about 3.11 M instructions (B4, below), against 0 rule lists and 0 tests |
| Keep recent hosts' Clean-up rules built | feature | `filter_lists.host_cache: 0` | 1 rule list built per host the cache misses, 0.063 a page on B4's one-host site (its one host, once), and 689 bytes held per host, 705,536 at its default 1,024 hosts (B4's `many_hosts`), against 1 rule list built per page and 0 bytes |
| Retry a short page's main content | feature | `extraction.readability: single_attempt` | up to four main-content attempts on a page that yields under 500 characters at `retry`, its default, against one; on B4's article site each page yields more, so both make one attempt a page |
| Read the Record's formats and fields | feature | omit the fields and formats you do not need | B1's two fields read the page's one tree, or its streaming pass, with selectors compiled once for the engine: no parse or selector compilation of their own |
| Keep the page's Record | feature | `dataset.records: false` | 1 validation, 1 serialization, 1 deep copy and 2 lookups of a value constant for the Run per Record, against no Record |
| Write the Provenance log | feature | `provenance.log: false` | 1 task spawned per Run-trace entry, 17 entries for 16 pages, against no entry |
| Commit the attempt's outcome | needed | — | 1.539 run-file transactions per attempt at `full` (B1's cell `concurrency_16`): the attempt's claim and its outcome; at `batch`, the default, the Run's changes are written in Run-state batches with a threshold of 1,000 attempts, evaluated after each atomic group |
| Sync the outcome to disk | feature | `run_state.durability: off` | 1.539 syncs per attempt at `full`, against 0.924 at `fast` (B1's cells `concurrency_16` and `durability_fast`); `batch`, the default, syncs one per Run-state batch, `periodic` one per `run_state.commit_interval`, and `off` skips ordinary batch syncs but retains the clean-stop sync, the unclean marker and WAL maintenance |

The Filter lists' and the readability rows are counted by B4 (`just counts --family B4`, spec #2164), on its 16-page article site with Foxhound's defaults otherwise. Its Callgrind figures are in the benchmark's own build, so they compare with each other, not with a release build's. The clean-up's removal reads 887,064.563 instructions a page (`F1.clean_up_instructions`), 25.5 % of the 3,477,288.063 it read before issue 2191, against a target of 40 %. That figure leaves out work paid once per engine or per loaded version (ADR 0138): the build of the version's generic set, 3,108,954 instructions a crawl in B4 (`F1.generic_set_instructions`), and the compilation of the selectors a crawl meets, 90,883 (`F1.selector_compilation_instructions`). Counting the generic set's build into B4's 16 pages puts the clean-up at about 1.08 M instructions a page, 31.1 % of the base, and a longer crawl spreads the build over more pages.

## Reading cleaned content

Use `extraction.removal_share: exact` when you need to know whether clean-up reduced Main content length by **more than 20%**. The default estimate can err in either direction. A removed banner can inflate it, and removing a container can hide an article without removing that amount of text directly. Exact mode reads the untouched document as well. Equal lengths can still conceal different words.

With Provenance logging enabled, one `formats` entry records a read of the cleaned page, even if the rules removed nothing. Empty, links-only and raw-only requests produce no such entry. Its absence cannot establish whether the call ran.

## A throughput configuration for an authorized site

For a site that authorizes this pace and the settings below, you can measure the cost of fetching pages and following links without keeping Records. This example changes several controls at once. Check the actual settings in a comparison report before using its results for your crawl.

```json
{
  "fetch": { "tier": "http", "block_classification": false },
  "site_preferences": { "respect_robots_txt": false },
  "politeness": { "domain": { "delay": 0, "concurrency": 16 } },
  "crawl": { "handler": { "concurrency": 16 } },
  "frontier": { "learning": false },
  "provenance": { "log": false },
  "dataset": { "records": false },
  "run_state": { "durability": "batch" }
}
```

Pair these settings with the code-free extraction `{ "formats": {}, "follow": "scope" }`. Set `politeness.domain.concurrency` and `crawl.handler.concurrency` to the requests you want in flight. `run_state.durability: batch` is the default, written out to show the level the combination keeps.

The Politeness is the default: `politeness.sharing: shared` and `politeness.delegation: true`. While no other engine of the user uses a domain, the Run's engine holds that domain's Delegation: it keeps the domain's Permits and state in memory, each Permit with no transaction on the Politeness file, and writes to the file at once what a site asked (a 429, a `Retry-After`, a backoff, a halved ceiling, a new Crawl-delay). Another engine that needs the domain recalls the Delegation, so the domain's limits hold across every Run of the user. `politeness.sharing: run` gives the Run a Politeness of its own instead, which no other Run sees.

An ordinary crawl defaults to one request in flight per domain key and one second between starts. The example changes that pace. A zero delay leaves the concurrency cap in place. A rate cap, adaptive delay, an applicable Crawl-delay, a backoff or a site's response can also restrict admission. Compare the effective tier, shared or private Politeness, pacing, requested output and durability on each side.

What it gives up:

- **robots.txt off** removes the automatic check of the site's rules. An explicit request to mark ignored rules or read a sitemap can still require a read.
- **`frontier.learning: false`** learns no URL rule, so URLs that differ only by a parameter with no effect are each fetched.
- **`fetch.block_classification: false`** moves no request to the browser for a Challenge and ends none `blocked`, so a page a site blocked can be among the successes. The Run needs review unless a failed Success check already rejects it.
- **`dataset.records: false`** keeps no Record: `run.records` reads none, and each request's outcome says `records_off`.
- **`provenance.log: false`** disables the optional log. Each retained Record still has its own Provenance.
- **`run_state.durability: batch`** uses `sync: each` by default. After a crash or power cut, at most one batch and the attempts in flight need repeating under those settings. With effective sync `off`, recovery discards the unclean Run folder. Keep a completed Checkpoint outside that folder before a crash.

## What the run's state survives

`run_state.durability` sets the run's Durability level: how the Run's state reaches the disk, and so what its run file keeps through a process crash and through a power cut. Each level is a preset of the `run_state.batch.*` keys and `run_state.commit_interval`.

| Level | Writes | Syncs | After a process crash | After a power cut |
|---|---|---|---|---|
| `batch`, the default | Run-state batches at the first threshold of 1,000 attempts, 1 s or 8 MiB | each batch | repeat at most one batch and in-flight attempts | same as a crash |
| `full` | each attempt's claim and outcome as a batch of its own (`synchronous=FULL`, with `fullfsync` on macOS) | each batch | only the attempts in flight are lost | only the attempts in flight are lost |
| `fast` | as `full` | no ordinary batch sync (`synchronous=NORMAL`) | only the attempts in flight are lost | recent commits may roll back, possibly many, without damaging the run state |
| `periodic` | as `full` | one batch every `run_state.commit_interval` (5 s by default) | only the attempts in flight are lost | at most that interval of work is lost |
| `off` | as `batch` | no ordinary batch sync (`synchronous=OFF`) | discard the unclean Run folder on opening. A fresh start begins new work | as after a process crash |

A level unfolds into its preset's keys at the layer that set it: a key set at that layer or a higher one overrides the preset's value, and a lock on the level locks every key of its preset. The table describes the intended thresholds. See the limitation on byte-triggered writes below.

| Key | Default | What it sets |
|---|---|---|
| `run_state.batch.per_attempt` | `false` | each attempt's claim written before its fetch and its outcome before anything is told outside, as its own batch: slowest, and a crash then loses only the attempts in flight |
| `run_state.batch.pages` | 1,000 | a batch is written once this many attempts have ended since the last |
| `run_state.batch.interval` | 1 s | age at which pending changes are due for a write, subject to the current atomic group |
| `run_state.batch.bytes` | 8 MiB | threshold in bytes of accepted rows, excluding rolled-back work. A group can cross the threshold |
| `run_state.batch.sync` | `each` | which batches reach the disk before the next starts: `each` survives a power cut, `interval` syncs one batch per `run_state.commit_interval`, `never` survives a process crash only, and `off` omits ordinary batch syncs and a crash invalidates the Run folder |
| `run_state.commit_interval` | 5 s | how often `run_state.batch.sync: interval` syncs a batch, and an idle Run's last changes |

ADR 0142 calls for the first enabled page, age or byte threshold to close a batch. Use a positive value or `none` for each. Zero is invalid. With `per_attempt` enabled, commits follow the attempt boundaries and ignore the three triggers. Atomic work can overshoot a threshold. Until [#4780](https://github.com/goodfetch/goodfetch/issues/4780) is resolved, do not rely on the byte threshold alone for live visibility. In a recorded check, a 19,654-byte Record stayed invisible to a second reader with only the 2,048-byte trigger active. The page trigger made it visible. Keep a page or age trigger enabled and check committed results.

A handler can read its own staged value by key. Lists of keys, Records, errors and Dataset counts read committed state. A read does not force a commit. If the attempt fails, the staged change goes with it. An independent write through the program's Run waits for its own commit and can survive the failed attempt.

The retained-state budget (`run_state.memory.budget`, 64 MiB by default) covers the Frontier, Leases and pending changes. With an enabled trigger, pressure can evict committed state without bringing the next batch forward. With all three triggers disabled, ADR 0142 requires a positive budget and a write on memory pressure or exhaustion. That safeguard still needs verification in [#4780](https://github.com/goodfetch/goodfetch/issues/4780). Keep a page or age trigger enabled instead of relying on the budget alone to limit pending work. A zero budget requires an active trigger and still allows pending changes while committed state is read from the run file.

A successful clean stop writes and syncs outstanding changes even at `off`. After a crash, check existing deliveries before repeating any work. A local rollback cannot undo a write already accepted by a Sink. The sent mark of a declared Effect has its own [synchronization rule](effects.md#before-the-first-send).

Use `config explain` to see the effective settings and their sources. The Run report identifies weakened settings. The Audit log and Usage ledger have separate guarantees.

## Charges after an interrupted Run

Check the Usage ledger before retrying a crawl after a crash. With the default settings, the Limit can lose an entire outstanding Slice even if the crawl used only four of its ten units. Unreadable state can also leave the full Slice charged for review. A stronger setting on resume cannot recover evidence lost before the restart.

## Browser recycling

A browser is recycled for memory growth only after its warm-up (`governor.browser.warm_up_pages`, 32 requests since its open pages last reached a new high-water mark), when its footprint passes `governor.browser.memory_growth` percent of its warm-up size (200 by default; unset turns growth recycling off), with at most `governor.browser.recycle_at_once` browsers of a Run draining for growth or request count at once (1 by default). `governor.browser.recycle_pages` is unset by default, and `governor.browser.memory_cap` is an absolute cap only, checked during warm-up as well (ADR 0143).

The earlier memory rule — recycling a browser once its footprint passed twice its size after one page — was a defect corrected here: it recycled healthy browsers that merely filled to their normal share of concurrent pages. No setting reproduces it exactly; the nearest settings are `governor.browser.memory_growth: 100` and `governor.browser.warm_up_pages: 1`.

## Hooks in code

Every Hook declared in code is a round trip to the program per Crawl request of its Labels: the request is leased to the program from its first Hook in code to its commit, counted in `crawl.handler.concurrency` (16 by default) alongside handlers, and makes the Run non-detachable (ADRs 0078, 0080, 0104). Each Hook call is bounded by `timeout.hook` (10 s by default, settable down to a Label), failing with `deadline_exceeded` naming `timeout.hook` when exceeded.

When a crawl cannot afford a round trip per request, declare a Script Hook in settings instead: it runs in the engine's Script sandbox with no round trip to the program and keeps a code-free crawl detachable (ADR 0051, ADR 0104).

There is no failed-request handler in code and no `request_ended` Hook on any SDK: read endings from committed state with `run.outcomes({ kinds, labels, after: "now" })` and `failedRequests()` without slowing the crawl; the observe-only stage `request_ended` reaches only Plugins and Script Hooks (ADRs 0102, 0104).

Give every Hook in code an explicit name (`{ name }` in TypeScript, `name=...` in Python, `.named(...)` in Rust): unnamed Hooks fall back to positional `stage#position` names that shift when another Hook is added, whereas explicit names stay stable in `hook_failed`, the Run trace, and unit tests calling `runHook` / `run_hook` (ADRs 0104, 0105).
