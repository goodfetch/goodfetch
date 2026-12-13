# Goodfetch's engine against the owner's intent: an architecture review

Written on 2026-11-10 by the `arch-review` session, read-only: no tracked file, branch, pull request or issue was changed, and nothing was built, tested or measured. Code is cited at `95935d9b2`; `main` at `21fe3ef3d` differs from it in documents only. What I verified myself in the code is in `verified.md` and marked **V**; what I read in this review's code maps is marked **R**.

> **Corrected on 2026-11-10 at 12:20 UTC by `reassessment.md`.** Sections 5.3, 5.4 and 7 (Decisions 1, 2 and 4) and item 1 of 6.2 are superseded. A benchmark against the competitors is already decided (ADR 0025) and ticketed (#173 to #189, #147, #313), so "no arm and no ticket" for Colly, Firecrawl and Collie's competitors is wrong; a counted ratio against Spider already blocks a merge by ADR 0134's amendment; the first ticket correction re-argued the owner's decisions on #2243 and is withdrawn. The code findings and the answer are unchanged.

## 1. The answer

**The owner's question:** does the engine need a deep rework to meet the intent, or are the current specs and tickets right about what needs to be done?

**No deep rework is needed. The architecture the ADRs decide is right, the code largely keeps it, and the six refactor specs aim at the right targets. They are not enough: as written they reach one of their three bars, and nine reworks that the intent asks for have no ticket.**

In five statements:

1. **The architecture is sound, and on safety it is ahead of every competitor read.** One engine behind an Operation catalog; a composition root with nothing self-registered; every task under an owner; every channel bounded but one; the actors the ADRs name are real actors (the Run registry, the run file's writer, the CDP connection, the Session's seat); four transition tables with no wildcard arm; one fetch driver over a one-method transport; a Guard that checks a click and proves it landed in 5 CDP commands where Playwright uses 17. Spider, the speed reference, is one `impl` of 13,437 lines with eleven copies of its crawl loop, tasks without owners and four unbounded channels. Nothing here should be rebuilt.

2. **The six specs are right about what they cover.** ADR 0142 and spec #2138 move the crawl's state to the one shape that makes Spider, pagesift, Scrapy and OpenSpider fast, one in-memory owner with nothing durable on a page's path, and keep what none of them has, an exact resume. #2139, #2164, #2194 and #2165 each rest on a practice their competitors show. Eight corrections to tickets are in section 6.2; none overturns a spec.

3. **By their own figures the six specs miss two of their three bars, and no ticket owns the remainder.** After #2138 a page still costs 1.76 times Spider's instructions (#2176). After #2139 the browser cell stands at about 45 s against scrapy-playwright's 33.8 s. Memory is the bar they reach. The code shows where the remainders are: values parsed and copied again and again along a page's path with no counted row to see them (N4), and a page's browser work done one command and one task at a time (N6).

4. **Four places break rules the ADRs state, and tickets are about to be built on two of them.** The `Run` handle is a context object of 63 methods cloned at 90 sites (N1). A Session's and a Page's state has no owner: one engine-wide lock and six tables per page (N2), under #2181 and #2182. A served page sits in an engine-wide table until someone removes it (N3). The crawl's failures travel as strings, and a panicked attempt gives nothing back (N5).

5. **On features, Goodfetch is above its competitors where the engine is built and below every one of them at the surface.** No program can hold a `Page`, a `Session`, a `Locator` or a `Crawl` in any language; 1,224 of 1,510 tickets are open. "Features above its competitors" is a promise today, and the SDK surface is what turns the built engine into a fact a user can check.

**Two findings the owner should have at once:**

- **The default crawl has never been measured, and it is not the path the specs describe.** Under the default `fetch.tier: auto`, every HTTP request is sent from a browser page opened and closed for that request, and with `frontier.learning` on, every document is parsed to a tree and run through the main-content step (V). The owner's decision of 2026-11-10 reads "at least Spider" on a cell at these defaults. Decision 1.
- **Learning's evidence grows without a bound on the default settings.** For *N* pages of one path that differ by one query parameter, the run file takes about *N*²/2 evidence rows, all read again for each page, on the writer's thread (V, by reading; not run). No benchmark fetches a URL with a query, and no ticket names it. N7.

**Where no rework is needed** (section 2 has each with its evidence): task ownership; the composition root and dispatch; a Connection's loop, framing and transport seam; the event stream; Settings; the Run registry and its Lifecycle; the run file's writer; Leases and Run epochs; the Resource governor; the engine's egress policy, resolver, masks, Secrets and "Needs you"; the delivery loop's shape; the Session pool; Datasets; the fetch driver, its chain and its transports; the CDP connection; navigation, the Guard and typed failures; the Session's and the Page's transition tables; the CLI generated from the catalog; `just counts`.

**What follows:** the verdict part by part (2), the nine reworks no ticket covers (3), features against each competitor (4), performance and what a gate would be (5), the campaign's fit and order (6), four decisions for the owner (7), what could not be verified (8), sources (9).
## 2. The verdict, part by part

**How to read it.** Each part of the engine gets one of three answers: **sound** as it is; **covered**, a rework that a spec or ticket holds, with a word on whether its design is right; **not covered**, a rework no ticket holds, detailed in section 3 under the number given. Code is cited at `95935d9b2` (2026-11-09 23:58 +0100), the commit every code map read; `main` at `21fe3ef3d` differs from it in eight document files and no code (`git diff --stat`, 2026-11-10). **V** marks a statement I verified myself (`verified.md`); **R** marks one read in a code map or trace of this review, named, and not re-read by me.

### 2.1 The engine (`goodfetch-engine`)

| Part | Answer | Evidence | Ticket, and whether its design is right |
|---|---|---|---|
| Task ownership (`tasks`): the owner tree, the blocking policy, actors on named threads | **sound** | 361 lines behind `TaskOwner`; every task in every map starts through it; no bare spawn found in any slice (R, all 16 maps) | — |
| The CPU pool for Page analyses | **covered** | permits over Tokio's blocking pool: `tasks.rs:147-166`, `:321-335` (V), against ADR 0138's "not Tokio's blocking pool" | #2200, decided by the owner on 2026-11-10: threads of the pool's own. Right. Its reference is pagesift's resident per-core pool with thread-local parse buffers (`competitors/rust-crawlers.md` Q3). #2164's text still says "the existing one": one sentence to align |
| The composition root; dispatch; `Handler::new` | **sound** | ten contributions in one explicit list, checked once (`composition.rs:398-411`, `engine.rs:119-144`); a handler is `async fn(P, CallContext) -> Result<R, CallError>` (`composition.rs:323-354`); each of the 110 operations has exactly one handler (R: `code/engine-core.md`, `code/surfaces.md`) | — |
| A message's decode and encode | **covered** | twice each through `serde_json::Value` (`composition.rs:335`, `:343`, R) | #1898, #2066. Right, on one condition the ticket should state: `Value` is the dispatch interface today, so `Request`, `Response`, `Handler`, `Guard` and `CallNotifier` change together (`code/engine-rpc.md` §7 W1) |
| A Connection's loop, framing, handshake, the transport seam, the event stream, Settings | **sound** | one loop per Connection with a transition table; framing and handshake free of I/O and fuzzed; a Run resolves its settings once; no producer waits on a subscriber (R: `code/engine-rpc.md` §7) | — |
| The Run registry and the Lifecycle | **sound** | one actor, mailbox 256, one transition function with no wildcard arm (`runs/lifecycle.rs:29`, `:92`, V); a Run's end is one deep path (R) | — |
| `runs.rs` as a file and the `Run` handle | **not covered** | 6,576 lines; `Run` has 63 methods and is cloned at 90 sites; `impl Run` (`:1314-2548`) never passes through the registry's loop, which the file's `Size:` line gives as its reason to stay whole (V) | section 3, **N1** |
| The run file's writer: group commit, epoch fence, savepoints | **sound** | one actor on its own thread (R: `code/engine-state.md`) | #2166 adds sealed batches to it. Right |
| The writer's interface, and SQLite as the interface of state | **covered in part** | closures over `&Connection` (`run_state.rs:703-710`, V); nine groups of composition interfaces name `rusqlite` (R: `code/engine-core.md` "Extra"); 71 source files in 7 crates name it (V) | #2138's tickets move the crawl's page path off it. What they leave unnamed: `Gate` (15 methods, V), `Gates::open`, `Journal`, `ReportPart`, `ProgressPart`, `Initialize`. Section 6.2 gives the lines to add |
| Politeness | **covered** | a Permit is 2 ungrouped transactions, 20 statements and 2 thread round trips (R); each job runs alone on the actor (`politeness.rs:487-491`, V); `PermitRule` takes a connection (`:172`, V) | #2170–#2173, #1899. Right: rules on plain values, an in-memory store, Delegations. No competitor shares Politeness across processes, so there is no design to copy; the recall of a Delegation is a small distributed protocol and deserves a model beside the run fencing one (#2174 covers only the batch boundary) |
| Usage charging | **covered** | a blocking hop, a mutex and a ledger read per item (`runs.rs:1260`, V; `ledger.rs:309-326`, R) | #1888. Right |
| The Resource governor | **sound** | two short critical sections a page (R) | #1889 for its sampler's reads |
| The Audit log; the Run trace; the per-user stores | **covered** | neither is an actor; an Audit entry is about four transactions and four syncs; the Run trace has three writers with three mechanisms (R: `code/engine-periphery.md` §5–6) | #1885–#1887, #1886, #1890, #1891. Right: one writer actor per store and per Run |
| The engine's outbound network: `egress`, `dns`, `happy_eyeballs`, `tls`, `mask`, `secrets`, `needs_you`, `clock`, `entropy` | **sound** | the egress `Gate` makes the order URL, lookup, addresses a matter of types; `needs_you` and `secrets` are drivers over narrow primitives (R: `code/engine-periphery.md` §7) | small notes in section 3, **N4** (masking with no Secret) and **N9** |
| The Daemon | **sound, with one departure** | its state sits behind a Tokio mutex held across two awaits (`daemon.rs:322`, `:383-392`, V); one unbounded channel (`:537`, V); the handover decides outside the loop | not covered: **N9** |
| The Simulation of ADR 0060 | **covered** (not built) | no `turmoil` in `Cargo.toml` or `Cargo.lock` (V) | #359, #360 under spec #325 |

### 2.2 The crawl (`crates/foxhound/`)

| Part | Answer | Evidence | Ticket, and whether its design is right |
|---|---|---|---|
| The delivery loop's shape | **sound** | one task owns the gate, the Permits, the Session pool and a `JoinSet` by `&mut` (R: `code/crawl-delivery.md`); this is Spider's and pagesift's shape | — |
| The loop's waits: lease, admit, charge and settle one after another, each around a writer round trip | **covered** | `delivery.rs:1600-1611` (V); 3 Politeness round trips, 2 writer jobs and 2 blocking hops a page in the raw cell (R: `traces/http-tier-page.md` §4) | #2138 (#2243–#2246, #2167), #1888, #2134. Right; section 6.2 gives three corrections |
| The Frontier: admission, the visited set, the per-domain queues | **covered** | it owns no state: 35 public functions take a connection (V); 9 to 10 statements per new link on the writer's thread (R) | #2244, #2167, #2169 (ADR 0142). The direction is the competitors' own. The tickets do not state the Frontier's interface once the state is in memory, nor who owns the per-domain queues (#2194 notes it) |
| Staging | **covered** | a staged admission runs twice (`staging.rs:183-205`, `:485-492`, V) | #2245. Right |
| Leases and Run epochs | **sound** | a TLA+ model with trace validation; a resume settles every leased row (R) | #2174 adds the batch boundary |
| The Session pool (the crate) | **sound** | a plain value that decides in memory and hands back a `Changes` to write (`pool.rs:288-413`, R: `code/frontier-data.md`) | #2243 moves its draw out of the writer's job; #2178 changes its growth. Right |
| Datasets | **sound** | only a `Checked` value commits; validators built once a Run; readers never queue on the writer (R) | #1897 for the copy and lookups |
| Learned rules | **not covered** | evidence grows by one row per earlier page of the same path, with no bound, on the writer's thread, on by default (`rules.rs:1099-1168`, `:988-1006`, V) | #2169 says the evidence is "written behind" without saying learning has no decision apart from its SQL. **N7** |
| A panicked or cancelled attempt | **covered in two parts, not as a whole** | `delivery.rs:493-501` drops it from settling (V) | #2178 settles its Session, #2195 its bytes; its handler place, Permit and leased row have no ticket. **N5** |
| `delivery.rs`, `attempt.rs`: failures as strings | **not covered** | the backoff class is read from `net::ERR_…` text (`delivery/politeness.rs:99-103`, V); no typed error in `goodfetch-crawl` or `goodfetch-frontier` (V) | **N5** |
| The fetch driver, the chain, `Transport::send` | **sound** | one method, three adapters in `src/`, six in tests; redirects, resends and cut bodies written once above it (R: `code/fetch-transport.md` §7) | — |
| The body's path: gathered whole, copied, decoded | **covered** | two whole-body copies, three when compressed (`driver.rs:771`, `charset.rs:155`, R); decoding on the async worker | #2187, #2188. Right: it is Spider's shape (`competitors/spider.md` §4.3). One addition: the engine and the fetch tier each decode zstd under a different window rule (V); #2187 should leave one decoder |
| `tiers.rs` and the seam between the fetch tier and the page crate | **not covered** | `FetchTiers` has 36 methods; two engine-wide mutexes hold the served pages (`tiers.rs:127`, `:130`, V) | **N3** |
| The HTTP admission held through a Page analysis | **noted, not ticketed** | `chain.rs:359-365`, `tiers.rs:1051-1053` (V) against ADR 0138's note | #2194's body records it; none of #2195–#2197 changes it. pagesift keeps its permit through extraction on purpose (`fetch.rs:78`). Once #2195's byte count bounds the waiting pages, either give the admission back first or amend ADR 0138: one line in #2195 |
| Page analysis; the clean-up; the main-content step | **covered** | no module owns the analysis: three crates each make their own hop (R: `code/extraction.md`) | #2164. Right: the streaming pass on the page's task is Spider's; the bucketed rule index is Stylo's and uBlock Origin's. #2189's criterion fails as written and waits for the owner |
| The default crawl: `auto` and learning | **not covered** | each HTTP hop under `auto` opens a browser page of its own; with learning on no document streams (V) | no ticket measures or questions it. **N8**, and the first "Decision needed" |

### 2.3 The Page (`goodfetch-cdp`, `goodfetch-page`)

| Part | Answer | Evidence | Ticket, and whether its design is right |
|---|---|---|---|
| The CDP connection | **sound** | one task owns the pipe and the pending map behind bounded channels (`connection.rs:242`, `:330`, `:397-399`, V); the commands of a page the browser detached fail at once | #2071 for one encode and one decode. Right. Not ticketed: events delivered to every subscription (`:522-549`, V), in **N6** |
| Navigation; the Guard; typed failures; a browser's supervision | **sound** | one round trip checks and arms, a second proves the input landed (R: `code/page-driver.md` §7); Playwright needs 17 commands for the same proof | #1893 sends the Guard's script once. Right: it is Playwright's standing injected script |
| The isolated world per read | **covered** | every read makes the world again (`driver.rs:1017`, V) | #1892. Right |
| The Session's and the Page's transition tables | **sound** | `sessions/lifecycle.rs:67`, `:270`, `:557` (V) | #2182 adds `released` through the same function. Right |
| Who owns a Session's and a Page's state; `PageDriver`; a seam above CDP | **not covered** | one engine-wide lock for every Session (`sessions.rs:122-127`, V); a page is a row in at least six tables; 44 files name `goodfetch_cdp` (V) | #2181 builds a task set, #2182 resets the tables one by one. **N2** |
| Interception | **covered in part** | every request paused (`interception.rs:1082-1095`, V); a task per paused request (`pipeline.rs:316-318`, V) | #1895 covers refusals and a Session with no rule. The default Filter lists keep `Fetch` on, so a default Session gains nothing. **N6** |
| The Consent runner and live hiding | **covered in part** | the bundle is registered for each page opened; `consent.handling: off` removes no work (R: `code/page-interception.md`) | #2182 registers once per reused page; #1894 shares the detectors' read. The off state has no ticket: **N6** |
| The browser pool, its recycling, the Browser cache | **covered** | 43 launches where 13 were needed, a process walk per page, a digest of the build per launch (R: `traces/browser-tier-page.md`) | #2139 (#2177–#2180). Right: on-demand growth and reuse are Crawlee's and Spider's; recycling on memory growth after a warm-up is finer than Crawlee's page count |
| A click's input | **not covered**, one line | three sends awaited in turn (`driver.rs:1120-1127`, V); ADR 0019 says "one burst" | **N6** |
| Browsers off Unix | **not covered**, not built | `launch.rs:417-423` (V) | none found by title; #577's body mentions it. **N9** |

### 2.4 Surfaces and tools

| Part | Answer | Evidence | Ticket, and whether its design is right |
|---|---|---|---|
| The CLI generated from the catalog; codegen's one plan and its check | **sound** | a new operation becomes a command with no code (R: `code/surfaces.md` §7) | — |
| The SDKs | **covered** (not built) | no `Page`, `Session` or `Locator` in any language (V) | specs #604–#611. Not judged ticket by ticket. One gap to check before they start: the generators read no operation kind (`xtask/src/codegen/layer.rs:60-70`, R), where ADR 0099 says shapes come from declared kinds |
| The MCP server, Framework adapters, Integrations | **covered** (not built) | four READMEs (R) | specs #604–#611 |
| `just counts` | **sound** | 95 counters, each proven able to fail by a planted unit (R: `code/tooling.md` §8.4) | — |
| `just compare` | **covered in part** | section 5.2 | #2212–#2218, #2136, #2175, #2201. Not covered: Collie's cells, a steady-rate reading, a base revision, a row that can fail. Section 5.3 and 5.4 |
## 3. The reworks no ticket covers

Nine, in the order of what they hold up. None changes a decided architecture: each applies a rule the ADRs already state (ADR 0060's "state with one owner is an actor", ADR 0126's one concern per module, ADR 0127's translation points, ADR 0140's counted work) to a place the campaign's six specs do not reach. Each entry says where, what is wrong against the owner's intent, the target, what the target rests on, the consumers a change reaches, and what holds the features in place. Drafts of the two ADRs and of the spec they need are in `drafts/`.

### N1. A Run's services are narrow values, and `runs` is the registry alone

- **Where.** `crates/goodfetch-engine/src/runs.rs`: 6,576 lines; `Run` (`:1235`, `#[derive(Clone)]`, `impl` `:1314-2548`, 63 methods); `Registry` (`:4013`, `impl` `:4091-5998`); 33 modules imported, the longest list of `modules.toml` (V). `CallContext`, 16 accessors (`composition.rs:163-282`, R).
- **What is wrong.** `Run` is a context object: whoever holds one reaches the writer, the charging, the progress, the trace, the entropy, the settings, the admission and the registry. It is cloned at 90 sites (V), named 316 times in 63 files of 4 crates, and 20 of its methods only pass through (R: `code/engine-runs.md`). The file's `Size:` line says it stays whole "so every change to a Run's state passes through one loop" (`:45-46`); the 1,236 lines of `impl Run` never pass through that loop. Reads and writes that concern one Run (`key_value_store.set`, a page's body, readers) cross the registry's mailbox and wait behind a `Start` or a `Resume`, which do disk work and lock retries of up to about a second inside the loop (R). The engine names a Foxhound setting (`runs.rs:65`, `PROVENANCE_LOG`) and matches `RunKind::Crawl` twice to choose behaviour (`:5763-5766`, `:6004-6008`, R). A blocking SQLite write runs on an async task (`run_index::write`, `:6331`, V).
- **Target.** `runs` keeps the registry actor and the Lifecycle. What a Run offers becomes separate values, each with one job, built when the Run opens: its state (the writer's handle), its charging, its progress, its trace, its resolved settings, its task owner. A handler's registration says which it takes, so what an operation may touch is visible where it is listed. Work on one Run goes to that Run's own state, never through the registry's mailbox. The Provenance switch and the "who ends this Run" rule arrive from the composition, so the engine names no Foxhound item.
- **Rests on.** `STYLE.md` (one concern per module) and ADR 0126; the mandate's "deep modules with small interfaces"; the repository's own precedent, commit `823766a89` of 2026-11-07, which did this for the engine's services ("pass the engine's services down instead of reaching them through Runs", R: `code/engine-core.md` §7); Playwright's `PageDelegate`, the narrow seam its server code is written against (`page.ts:59-110`).
- **Consumers.** Every handler through `CallContext::runs()`; the composition's `Driver`, `Initialize`, `ReportPart`, `ProgressPart`, `CleanUpVersions::held(&Run)`; `goodfetch-crawl` (delivery, lease, staging, progress), `goodfetch-fetch-tier` (gate, tiers), `goodfetch-page` (sessions, pages, trace), `goodfetch-dataset`.
- **What holds the features.** The change is type-directed: the compiler lists every reader. The Lifecycle's table and its tests do not move. The protocol conformance suites and each crate's `tests/it` run through the protocol and see no difference. `xtask`'s module check holds the new import lists. B1's and B3's counted rows must not rise.
- **When.** After #2138's group, which removes `Run::admission`, the per-item charge and the lease calls, and before any feature spec adds to `Run`.

### N2. A Session and a Page each have one owner, and the browser seam sits above CDP

- **Where.** `crates/goodfetch-page/src/`: `sessions.rs:122-127`, one `Arc<Mutex<State>>` "which every call of every Connection shares" (V), behind a type of 40 methods spread over four files (R). A page's state is a row in at least six engine-wide tables keyed by `PageId`, each behind its own lock: `State.pages`, `page_events.rs:203`, `dialogs.rs:73`, `interception.rs:156` and `:235-237`, `page_functions.rs:766-768`, `consent/walls.rs:81-88`; taking a page out of each is written at five sites (R: `code/page-sessions.md` W3). `PageContext` has 45 methods over six locks (`interception/pipeline.rs:102-142`, R). `PageDriver` (`driver.rs:1000`, V) has 13 fields and 52 methods, eight of which hand the raw connection out, at about 46 call sites (R); 44 source files of the crate name `goodfetch_cdp` (V). No Session and no Page has a task owner: lifetimes rest on reference counts, and #1763 was a repair of that (R). Five tasks read one page's events, and four of them end silently when their subscription falls behind; the request dispatcher ending so would leave its page's requests paused (R, read, not run).
- **What is wrong.** State that several tasks change sits behind locks where ADR 0060 asks for an owner. A new per-page part costs a new table and five edits, and a missed one keeps a browser and a Run alive. #2182 (a Session's page serves its next request) must reset eight tables one by one, and lists five open questions about it. Firefox and WebKit (ADR 0019, #739) have no place to attach: nothing stands between the page's logic and CDP.
- **Target.** The ownership tree of ADR 0060 continued below the Run: browser, then Session, then Page, each a child task owner holding its own state as one value. A Page's parts (events and listeners, dialogs, interception state, init scripts, Consent walls, the kept world, the pending navigation) are fields of that value; a call reaches the Page through its handle; closing a Page drops the value and its tasks with it; releasing one (ADR 0143's Spare page) replaces the value. The two transition functions stay the rule and move inside the owners. Above `goodfetch-cdp`, one interface that the Page's owner drives, filled by Chromium's adapter first.
- **Rests on.** Playwright v1.65.0: `PageDelegate` with five browser adapters, and the waiting logic written once above it (`competitors/playwright-puppeteer.md` A4.1). chromiumoxide v0.9.1: one owner of targets, sessions and frames, with no lock (`handler/mod.rs:55-86`). Puppeteer 25.16.0: one `api/` over CDP and BiDi. ADR 0060 and Tokio's actor practice.
- **Consumers.** `BrowserPages` and `HandlerPages` (the fetch tier's seam); every `page.*`, `locator.*`, `route.*`, `dialog.*` and `session.*` handler; the crawl's attempt through `PageValue` and `LeaseCheck`; #1892 to #1895 of spec #1838; #2181 and #2182 of spec #2139, which should be built on it.
- **What holds the features.** The transition tables and their 466 lines of tests; the page and protocol conformance suites; the browser-tier journeys; the Blocks and Consent prompts suites; the stealth checks; B2's rows C1 to C5 and C7, which must not rise; the Guard's script tests.
- **When.** Before #2181 and #2182. The other tickets of #2139 (#2177 to #2180) do not depend on it.

### N3. A served page belongs to its attempt

- **Where.** `crates/foxhound/goodfetch-fetch-tier/src/tiers.rs`: `FetchTiers`, 36 methods and 11 jobs (R); `pages: Mutex<Pages>` (`:127`) and `handed: Mutex<HandedOvers>` (`:130`), engine-wide (V), with whole-document copies made under the lock (R). The page crate finds an attempt's hand-over by its Run through a `task_local!`, "the attempt that handed `run`'s pages over last" (`tiers.rs:171-176`, `:1855-1871`, R). `HandlerPages` (6 methods) and `BrowserPages` (8) cross the two crates in both directions (R).
- **What is wrong.** A served page stays in an engine-wide table "until one explicit call" removes it; a missed call is a leak, and one is suspected for the browser rows (R, read, not run). The lookup by Run is a guess the trait's own text has to explain.
- **Target.** What a fetch returns (the body once as `Bytes`, the read results, the handle of a kept tree) is a value its attempt owns and drops. The page crate is given that value's handle, not a table. `FetchTiers` becomes the tier driver; the per-attempt page is its own type.
- **Rests on.** Spider's page task owns its `Page` and returns it (`W:9112-9116`); crawlee-rs keeps a request-scoped context; Rust's ownership in place of a removal call.
- **Consumers.** The crawl's attempt; `goodfetch-page`'s `page_value` and the handler reads in `pages.rs`; #2187 and #2189 (the body kept once), #2195 (its byte count's guard holds this value), #2182 (`BrowserPages` gains a release).
- **What holds the features.** The fetch tier's integration suite over the Proving ground; `untouched::tests`; B1.
- **When.** With #2164's #2187, which already rewrites what a served page holds.

### N4. A page's values are parsed once and carried, and the copies get rows

- **Where.** Reported by `traces/http-tier-page.md` §7 unless marked: the URL is parsed 8 times a page (the egress judgement parses its text again at `transports.rs:873-874` and `engine/egress.rs:641`); the headers are copied 7 times; the `HttpTier` and its egress policy are cloned per attempt (`tiers.rs:947-969`, V); `Run` is cloned at least 6 times; a Session's row is written twice a page (R: `code/frontier-data.md` §5); `Masks::apply_value` rebuilds every object and takes a lock per string for a Run with no Secret (`mask.rs:368-388`, R). `F1.bytes_allocated` reads 234.45 against a contract of 2 under Exception X3, and no spec has it as its subject.
- **What is wrong.** `STYLE.md` forbids these on a per-request path, and the mandate asks for "no allocation, copy, lock, transaction or parse on a page's path that the design does not need". By #2176's own projection, 858 k instructions a page remain against Spider's 487 k once #2138 and the three tickets before it have landed. No ticket owns that remainder; this is the work it is made of, as far as the code shows. The profile of section 5.3, item 1, will rank it.
- **Target.** A crawl request carries one parsed URL, with its key and its domain key, from admission to outcome, in a type that cannot be built unparsed. Headers travel as one shared value. What is fixed for a Run (the tier, the egress policy, the readers) is behind one `Arc`. Masking returns its input untouched when the scope holds no value. B1 gains rows for URL parses, header copies and tier clones per page, each with a Cost contract; `F1.bytes_allocated` gets its spec.
- **Rests on.** Spider: one body copy, then moved into `Bytes` (`P:5204-5215`, `P:3748`); interned URL symbols (`interner.rs:77-78`); the scope filter runs before a link is allocated (`P:2816-2856`). pagesift: thread-local parse buffers and a DOM reused per worker (`competitors/rust-crawlers.md` Q3). The `principle-type-system-discipline` skill: parse at the boundary.
- **Consumers.** `goodfetch-frontier` (`Key::of`, `admit_in`), `goodfetch-crawl` (work items, the attempt), `goodfetch-fetch-tier` (`Hop`, the driver, the transports), the engine's `egress::judge` and `mask`.
- **What holds the features.** The new rows prove the fall and `--prove` shows each can fail; the conformance cases of ADRs 0118 to 0120 (URL identity, redirects, decoding) pass unchanged.
- **When.** After #2138 and #2164, on a fresh profile.

### N5. The crawl's failures and an attempt's holdings are typed

- **Where.** `delivery.rs:493-501`: `.filter_map(Result::ok)` leaves a panicked or cancelled attempt out of settling (V). `Answer::Failed { code: String, details: Map }` is read back by key in six places (R). The backoff class is recovered from `net::ERR_…` text inside the error's details (`delivery/politeness.rs:99-103`, V), though the driver has a typed `TransportFailure` with 22 variants that stops at its own boundary (R: `code/fetch-transport.md` W2). `goodfetch-frontier`, `goodfetch-session-pool` and `goodfetch-dataset` return `rusqlite::Result` from their interfaces, and failures that are not SQLite's travel dressed as SQLite's (R); neither `goodfetch-frontier` nor `goodfetch-crawl` has a `thiserror` type (V). A transport failure nobody recognises is neither logged nor kept (R).
- **What is wrong.** Against `STYLE.md` ("each crate has its own typed errors") and ADR 0127. A panicked attempt keeps its handler place, its Permit, its Session use and its leased row until the Run ends (R: `code/crawl-delivery.md` Q4); #2178 and #2195 each repair one holding.
- **Target.** An attempt's holdings are the fields of one value whose drop gives each back, so a panic or a cancel settles as any end does. The attempt's failure is an enum the retry rule and Politeness match on. Each Foxhound crate has its own error type; an unknown failure is kept and logged at its translation point.
- **Rests on.** `STYLE.md`, ADR 0127; RAII; Tokio's `JoinSet`, which returns a `JoinError` carrying the task's ID for exactly this bookkeeping. The competitors are no model here: Spider's loop breaks its batch on a `JoinError` and leaves the URL marked visited (`W:9139-9141`), and a panic in Colly ends the process.
- **Consumers.** The delivery loop, the attempt, the retry rule, Politeness's backoff, the Run report; #2178 and #2195, which it absorbs.
- **What holds the features.** The `lease_lost` and retry tests; the run fencing model; one new test through the protocol: an attempt whose task panics gives everything back.
- **When.** Inside #2138's group, as a ticket beside #2167.

### N6. A verdict that needs no wait is answered where the event is read, and a part switched off does no work

- **Where.** `interception.rs:1082-1095` pauses every request with the pattern `*` (V); `interception/pipeline.rs:316-318` spawns a task per paused request (V). The three Filter lists on by default keep `Fetch` enabled, so #1895's "a clean Session pauses nothing" does not reach a default Session (R). A CDP event visits every subscription of the browser's connection, compared by session only (`connection.rs:522-549`, V). A page costs 37 CDP commands, 13 of them awaited in turn before `Page.navigate`, and about 20 tasks (R: `traces/browser-tier-page.md`). The Consent runner's bundle of 543,898 bytes is registered for each page opened, and `consent.handling: off` removes none of that work (R). A click's three mouse events are awaited one by one (`driver.rs:1120-1127`, V), where ADR 0019 says "one burst".
- **What is wrong.** Against ADR 0140's contract that a feature switched off counts less, and against the bar: #2139 projects the browser cell at "about 45 s" after its own tickets, against scrapy-playwright's 33.8 s. As with N4, no ticket owns the remainder.
- **Target.** A paused request whose verdict needs neither a handler nor a wait (a Filter list's, the egress policy's on a literal address, the cookie guard's) is answered by the dispatcher on its own task. Only a Route with a handler, the navigation gate or a Permit's wait gets a task. Subscriptions are indexed by session and method. A page's set-up commands that do not depend on each other go out together. The Consent runner is registered only where `consent.handling` is on. The three mouse events go out as one burst.
- **Rests on.** chromey 2.58.2 decides inside the connection's handler task (`handler/network.rs:1053-1130`). Playwright v1.65.0 filters events by session then method (`crConnection.ts:82-84`, `:178-182`), sends a page's set-up under one `Promise.all` (`crPage.ts:498-587`) and writes the three mouse events before reading an answer (`input.ts:275-287`). Spider sends its per-page set-up under `tokio::join!` (`chrome.rs:1588-1690`).
- **Consumers.** `goodfetch-cdp`'s subscriber list; `goodfetch-page`'s interception, bring-up, consent and driver; rows C1, C5 and C7, and a new row for tasks spawned per page.
- **What holds the features.** The Interception order's conformance tests; the egress conformance suite (ADR 0043); the stealth checks; the Consent prompts suite; B2's rows.
- **When.** With spec #1838's CDP tickets and #1895, which already open these files.

### N7. Learned rules decide in memory and keep bounded evidence

- **Where.** `crates/foxhound/goodfetch-frontier/src/rules.rs`. `pairs` (`:1099-1168`) inserts one `rules_pairs` row per earlier page of the same host and path that differs by one parameter, with no limit; `judge` (`:988-1006`) reads every pair of that host and parameter into a `Vec` for each page that touched it (V). For *N* pages of `/item?id=…` that is about *N*²/2 rows and a full read per page, in a job of the run file's writer, with `frontier.learning` on by default. Read, not run: the Frontier's benchmark and its at-scale test use no URL with a query (R). With learning off, admission's half still reads and writes the rules and, by reading, can learn a cursor rule (R). `learn_redirect` has no production caller, so ADR 0120's "1 redirect" is not evidence in a crawl today (R).
- **What is wrong.** A collection that grows with the crawl and has no bound from a setting (`STYLE.md`); a feature switched off that still works; and no decision apart from storage, which is what ADR 0142's "written behind" needs first.
- **Target.** A value per host holds each rule's counts (matching pairs, the first differing pair, the examples its evidence sentence quotes) and decides. Its changes are written behind as a `Changes` value, the shape `SessionPool` already has in this repository. Evidence per parameter is bounded by the rule's threshold plus the examples a person reads. Learning off removes admission's half. Redirects teach.
- **Rests on.** pagesift learns its rewrite rules in memory from page pairs (`competitors/rust-crawlers.md` F1); `goodfetch-session-pool`'s `draw`, `settle` and `changes` (`pool.rs:288-413`).
- **Consumers.** `admit_in`, which must know the order of four calls into the rules; `learn`; `identity::merge_learned`; the Run report's `learned_rules`; #2169 and #2244.
- **What holds the features.** `learn/tests.rs`, 1,040 lines with a model test, through `learn` and `admit`; the conformance cases in `learned_rules.rs`; one new at-scale case with a varying parameter.
- **When.** Before #2169, as its prefactor.

### N8. The default crawl is measured and decided

- **Where.** `fetch.tier` defaults to `auto`; under it every HTTP hop is sent from inside the Session's browser, on a browser page opened and closed for that hop (`attempt.rs:886-896`, `pages.rs:929-935`, `sessions.rs:894-930`, V). The `wreq` transport, which gives a browser's TLS and HTTP fingerprint without a browser, is built, tested and wired into no Run (R: `code/fetch-transport.md` W5). With learning on, every document is parsed to a tree and run through the main-content step (V).
- **What is wrong.** Nothing is known to be wrong: nothing has measured it. The owner's decision of 2026-11-10 puts "at least Spider" on a cell at these defaults; Spider's default is a plain HTTP loop with robots.txt off.
- **Target.** A decision, set out in "Decision needed" 1.
- **Consumers.** #2175, #2176, #2183; ADRs 0020 and 0086.

### N9. Five small ones

1. **The Daemon's state belongs to its loop.** It sits behind a Tokio mutex held across two awaits, and the handover decides outside the loop that orders every other event (`daemon.rs:322`, `:383-392`, V); one channel is unbounded (`:537`, V). A possible wait cycle between the handover and `daemon.stop` was read, not run (R: `code/engine-rpc.md`).
2. **One content decoder.** The engine caps a zstd window at 8 MiB and says the HTTP tiers and the browser "give one frame one verdict"; the fetch tier allows up to `network.max_body_size`, 64 MiB by default, and says the same (`response_limits.rs:17-20`, `decoding.rs:101-112`, V). #2187 rewrites the read loop and should leave one.
3. **A timed-out CDP command leaves the pending map** (it stays until answered or detached: `connection.rs:488-497`, V); chromiumoxide and chromey evict on a timer.
4. **Browsers off Unix.** `launch.rs:417-423` refuses with "the debugging pipe is not built on this OS yet" (V); no ticket by title.
5. **The module check counts a name after `crate::` only when it is a module,** so `crate::CallError` through the root re-export passes unlisted (`xtask/src/modules.rs:127-128`, R).
## 4. Features

**How to read the tables.** "Promised" names the ADR or spec. "Built" is what the code at `21fe3ef3d` does and a user can reach, from the code maps and `verified.md`; "in the engine" means an operation exists and no SDK object reaches it. Each competitor cell is its own code at the tag in section 9, from `competitors/*.md`: **Y** built, **P** partial or opt-in, **N** not found, **?** not verified. "Today" compares what is built; "Once built" compares the promise, if it is built as decided, with what the competitors have built now. Dated 2026-11-10.

**One fact frames both tables.** A program cannot hold a `Page`, a `Session`, a `Locator` or a `Crawl` in any language: the TypeScript package exports `Collie`, `Run` and a Key-value store (`sdks/typescript/collie/src/collie.ts:41`), the Python package is 116 hand-written lines, the Rust crate exports the composition. The CLI, generated from the Operation catalog at run time, is the one complete Client (`code/surfaces.md` §7). By the tracker, 1,224 of the 1,510 tickets under the open specs are open, and 9 of the 286 tickets of the SDK and surface specs (#604–#611) are closed. Every competitor below ships the surface its users program against.

### 4.1 Foxhound

Columns: **Sp** Spider v2.53.9, **Sc** Scrapy 2.20.0, **Cr** Crawlee v3.18.2 and Crawlee for Python v1.11.1, **Fc** Firecrawl v2.11.0 self-hosted, **Co** Colly v2.2.0, **ps** pagesift v1.2.4, **OS** OpenSpider v1.0.0-beta.3, **cr** crawlee-rs `07dd6329`, **fC** fastCRW v0.43.1, **cb** crawlberg v1.13.0.

| Feature | Promised | Built | Sp | Sc | Cr | Fc | Co | ps | OS | cr | fC | cb | Today | Once built |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| Resume after a kill, each page crawled once and its outputs visible once | ADRs 0002, 0003, 0138 | yes: Leases, Run epochs, the run file | N | P | P | P | N | P | P | P | N | N | **above**: the others resume at least once, or lose a page in flight (Scrapy), or refetch up to about 5,000 pages (OpenSpider) | above |
| Frontier that does not grow in memory with the crawl | ADR 0004; ADR 0142 changes it to memory under a byte budget with a spill | yes: rows of the run file, 64 waiting per domain | P | N | N | Y | N | P | P | P | N | N | above on bound, below on speed | level with the best, bounded |
| Exact duplicate check | ADR 0005 | yes | Y | Y | P | Y | P | N | P | Y | Y | Y | level | level |
| URL rules learned from the crawl's pages; trap closing | ADRs 0005, 0120 | yes, kept in the run file | N | N | N | N | N | Y | N | N | N | N | **above**, with pagesift, whose rules are lost at the crawl's end. ADR 0005's claim that no competitor has this no longer holds | above |
| robots.txt on by default; Crawl-delay honoured | ADR 0086 | yes | N | P | N | P | N | Y | Y | N | P | N | above most; level with pagesift, OpenSpider | same |
| Politeness per domain, with a default cap | ADRs 0053, 0086 | per-domain Permits: yes. ADR 0086's default caps are not in the catalog (#684) | N | Y | P | N | P | Y | P | N | Y | P | level with Scrapy and pagesift; the default cap is missing | above |
| Politeness shared across a user's Runs and engines | ADR 0053 | yes, the Politeness file | N | N | N | N | N | P | N | N | N | N | **above**: no competitor shares it across processes | above |
| Backoff on 429 and `Retry-After`, per domain | ADR 0004 | yes | P | P | P | N | N | Y | Y | Y | P | P | level with pagesift, OpenSpider, crawlee-rs | level |
| Fair turn across domains | ADR 0004 | yes | N | Y | P | N | N | Y | N | N | N | Y | level with Scrapy, pagesift, crawlberg | above once #2197 lands (fewest in flight, Scrapy's rule) |
| HTTP and browser in one crawl, chosen by the engine | ADRs 0020, 0093 | yes: `auto` compares both tiers' results per Label and domain | P | N | Y | Y | N | Y | N | N | Y | Y | level in capability; **never measured** (section 5) | above: the only choice checked against the browser's own result |
| The same handler on every Fetch tier | ADR 0093 | in the engine; no SDK handler object | N | N | P | N | N | N | N | N | N | N | not reachable from an SDK | above |
| Headless browsers | ADR 0019: Chromium, Firefox, WebKit | Chromium on Unix; Lightpanda tier | P | N | Y | P | N | Y | P | N | Y | P | **below** Crawlee (three engines through Playwright) and Spider (WebDriver) | level |
| TLS and HTTP fingerprint of a browser on the HTTP tier | ADRs 0020, 0021 | the `wreq` transport is built and tested, and wired into no Run (`code/fetch-transport.md` W5); `browser_fetch` sends from the Session's browser | P | N | Y | N | N | P | N | P | P | ? | below Crawlee, whose default client impersonates | level |
| Stealth, Fingerprint methods, Challenge solvers | ADRs 0021, 0035; specs #598–#600 | 8 of 69 tickets closed | Y | N | P | N | N | P | N | N | P | P | **below** Spider | level or above |
| Proxy rotation, Session pool | ADRs 0006, 0092 | Session pool: yes. Proxy pools: open | P | P | Y | P | P | Y | N | Y | P | P | below Crawlee, pagesift | level |
| Filter lists on by default; Consent prompts refused | ADRs 0047, 0048 | yes, on Chromium | P | N | P | P | N | P | N | N | P | N | **above**: none handles Consent prompts by default with rules | above |
| Main content and Page formats | ADR 0007 | yes (`page.formats`) | P | N | N | Y | N | Y | N | N | Y | Y | level | level |
| Fields by CSS and XPath | ADR 0007 | yes | Y | Y | Y | P | Y | Y | P | P | P | P | level | level |
| Extraction by a model | ADRs 0009, 0091; specs #601–#603 | no `ai.*` operation; 0 of 61 tickets | Y | N | Y | Y | N | Y | N | N | Y | Y | **below** seven of ten | above if Grounding and Success checks are built as decided |
| Sitemaps | ADR 0004 | yes | Y | Y | Y | Y | P | Y | Y | Y | P | Y | level | level |
| Feeds, revisits, Continuous crawl | ADR 0139; spec #1836 | no; 0 of 21 tickets | P | P | N | P | N | Y | P | N | N | N | below pagesift | above |
| Datasets with a declared shape; Exports | ADR 0103 | yes | N | Y | P | N | N | P | Y | P | N | P | level with Scrapy; above the Rust crawlers | level |
| Delivery to stores (Sinks) with a stated guarantee | ADRs 0008, 0026 | no: every Sink ticket is open | N | P | P | P | N | P | N | N | N | P | **below** Scrapy's feed storages and Firecrawl's webhooks | above: none states a guarantee class |
| Hooks and Plugins, isolated from the engine | ADR 0033; specs #595–#597 | no; 0 of 71 tickets | P | Y | Y | N | P | P | N | P | N | P | **below** Scrapy and Crawlee, which extend in process today | above: none isolates |
| Partitioned crawl across machines | ADR 0054 | no | P | N | P | Y | N | Y | N | P | N | P | below Firecrawl, pagesift | level |
| Schedules | ADR 0036; specs #588–#590 | no; 0 of 33 tickets | P | N | N | P | N | Y | P | N | N | P | below | level |
| Usage and Limits | ADR 0041 | yes, the Usage ledger | P | P | P | P | P | P | N | P | P | P | above | above |
| Response cache; Response recordings | ADRs 0046, 0105 | open | Y | Y | N | N | P | Y | N | N | P | P | below Spider, Scrapy | level |
| Egress policy (SSRF) on every connection | ADR 0017 | yes, judged in the connector on each lookup | P | N | N | Y | N | Y | N | N | Y | Y | level with pagesift, fastCRW; above Spider, which checks redirect hops only | level |
| Layered Settings with an operator lock | ADR 0028 | yes | N | P | P | N | N | P | P | P | P | N | **above** | above |
| Run report; metrics; traces | ADRs 0029, 0050 | yes | P | Y | Y | Y | P | Y | P | P | P | Y | level | level |
| SDK languages; CLI; MCP | ADRs 0077–0083, 0011 | CLI: yes. SDK objects: none. MCP: none | Y | Y | Y | Y | Y | Y | P | P | Y | Y | **below every competitor** | level |

### 4.2 Collie

Columns: **Pw** Playwright v1.65.0, **Pp** Puppeteer 25.16.0, **St3** Stagehand core 3.7.3, **St4** Stagehand `main` 4.4.0, **bu** browser-use 1.0.0, **ab** agent-browser v0.42.0, **co** chromiumoxide v0.9.1 (with chromey 2.58.2 and headless_chrome 1.0.22 where they differ).

| Feature | Promised | Built | Pw | Pp | St3 | St4 | bu | ab | co | Today | Once built |
|---|---|---|---|---|---|---|---|---|---|---|---|
| A page API a program holds: Page, Locator, strictness, waits | ADRs 0019, 0085 | 89 `collie` operations in the engine; no object in any SDK | Y | P | P | P | N | P | P | **below**: nothing to program against | level with Playwright |
| What an action checks before input | ADR 0019 | unique, shown, enabled, stable, hit-tested, in one round trip (`code/page-driver.md` §7 S6) | Y | P | N | N | P | P | N | **level with Playwright, in fewer commands** | same |
| Proof that the input reached its target; a missed gesture replayed | ADR 0019 | yes: armed listener, disarm, replay | Y | N | N | N | N | N | N | level with Playwright; above the rest | same |
| CDP commands for one ready click | — | 5 (`traces/collie-action.md` §9a) | 17 | ~27 | ≥10 | ≥10 | 7 | 7 or 4 | 5 | **above** in count; read from code, not timed | above |
| One Gesture at a time per Page | ADR 0085 | yes | N | N | N | N | Y | Y | N | above the SDK libraries | same |
| A deadline per CDP command; every queue bounded | ADR 0060 | yes | N | P | N | N | P | P | N | **above** | above |
| Locator kinds | ADR 0085: Playwright's | a CSS selector only; a click takes no option | Y | Y | Y | Y | P | Y | P | **below** | level |
| Browsers | ADR 0019: Chromium, Firefox, WebKit | Chromium over a pipe, on Unix only (`launch.rs:417-423`); no seam above CDP | Y | P | N | N | N | P | N | below Playwright, Puppeteer | level with Playwright |
| Routes, dialogs, downloads, uploads | ADR 0085 | routes and dialogs in the engine | Y | Y | N | N | P | Y | P | below until an SDK reaches them | level |
| Closed shadow roots | ADR 0121 | open roots only | N | N | Y | Y | N | N | N | below Stagehand | level, without patching the page's main world |
| `act`, `observe`, `extract` | ADRs 0009, 0091 | none | N | N | Y | Y | N | P | N | **below** Stagehand | level |
| Replay of an action without a model, with the target verified | ADR 0013 (Plans, one Repair) | none | P | N | P | P | N | P | N | below Stagehand v3, agent-browser | above: no competitor verifies the target on replay |
| Success checks, Grounding, a Verdict | ADRs 0013, 0091 | none | P | N | N | N | P | P | N | below Playwright's `expect` | above |
| A bounded Agent call | ADR 0100 | none | N | N | Y | N | Y | P | N | below | level; Stagehand v4 removed its agent |
| Protection against repeating a side effect | ADRs 0010, 0106 (Effect journal, Reconciliation) | none: the catalog marks an operation `Effect` and no engine code reads the mark (`verified.md`) | P | N | N | N | N | Y | N | **below** agent-browser, which never resends a written command | above |
| Secrets kept from models and logs | ADR 0015 | Secret references and a mask on every output line | P | N | P | P | P | Y | N | level with agent-browser | level |
| Session isolation with its own egress | ADRs 0006, 0017 | yes, a relay per Session | P | P | N | N | N | P | N | **above** | above |
| Filter lists and Consent prompts by default | ADRs 0047, 0048 | yes | N | N | N | N | N | N | N | **above**: none has it | above |
| Borrowed browsers; Lent pages | ADRs 0022, 0056 | borrowing: yes. Lending: open | Y | Y | Y | Y | Y | Y | Y | level on attach | level |
| A record of what was done | ADRs 0016, 0029 | the CDP command log and the Run trace | Y | P | P | P | P | Y | N | below Playwright's trace with DOM views | level |
| No telemetry by default | ADR 0043 | yes | Y | Y | Y | Y | N | Y | Y | level; above browser-use | same |
| SDK languages; CLI; MCP | ADRs 0077–0083, 0011 | CLI only | Y | P | Y | Y | Y | P | P | **below** | level with Playwright |

### 4.3 What the tables say

1. **Where Goodfetch is above its competitors today, the engine already does the work:** exact resume, Politeness shared across processes, learned URL rules that survive a resume, the tier choice checked against the browser, Consent prompts and Filter lists by default, layered Settings with a lock, the Guard's check and its proof in five commands, a deadline on every command.
2. **Where it is below, the cause is unbuilt surface, not engine structure:** SDK objects, locator kinds, AI operations, the Effect journal, Sinks, Plugins, Schedules, Firefox and WebKit. The feature specs #588–#611 hold these.
3. **Three promises have no seam to be built on:** Firefox and WebKit (no interface above CDP: 44 files of `goodfetch-page` name `goodfetch_cdp`), browsers off Unix (the launch refuses with "the debugging pipe is not built on this OS yet"), and SDK objects (the SDK generators read no operation kind, so a sequence such as `page.on` is emitted as a plain method: `code/surfaces.md` §7). Section 3 treats the first.
4. **Three of the ADRs' "no competitor has" claims (ADRs 0005, 0088, 0138) need a new reading on 2026-11-10:** pagesift learns URL rules; agent-browser refuses to resend a written command and replays saved flows; OpenSpider resumes from a durable SQLite file with a stated bound. The claims that still hold on the code read: the same answer as the browser on every Fetch tier, outputs fenced by Run epoch, a replay that verifies its target (promised, unbuilt), Politeness shared across engines.
5. **The feature specs were written before the paths ADR.** The digests of #588–#611 cite no ADR after 0129, so none names its Shared path, its Cost contract or its `Size:` concern (`digests/specs-588-601.md`, `specs-602-609.md`, `specs-610-2023.md`). Each will add to `Run`, `PageDriver` and `PageContext` as they stand unless section 3's reworks land first.
### 4.4 What each competitor's structure does, and what Goodfetch does differently

The full readings, each with its "Against Goodfetch" table, are in `competitors/`. In one line each:

| Competitor | What makes it fast or capable | What Goodfetch does differently | Taken up by |
|---|---|---|---|
| Spider | one driver future owns the visited set and the pending links by `&mut`; two hand-offs a page; the page is parsed chunk by chunk in the task that reads the socket; nothing durable | state in the run file through a writer; the body parsed once whole, on a blocking thread; per-domain Permits; an exact resume; one loop where Spider has eleven | #2138, #2164 take the first three; the rest is kept on purpose |
| pagesift | the crawl's future owns the Frontier; page futures, not tasks; a resident per-core CPU pool with thread-local buffers; its own allocator and an HTTP client with 16 KiB buffers; the permit held through extraction | a task per attempt; analyses on Tokio's blocking pool; reqwest behind a seam | #2200 (the pool), N4 (buffers), #2195 (the bound) |
| OpenSpider | decisions in memory; one writer thread that only inserts rows, 200 to 4,000 pages a transaction, unsynced; 20 bytes a seen URL; a 10,000-entry window over SQLite | decisions inside the writer's transaction, synced by default | the model for ADR 0142's Run-state batch and spill; Goodfetch adds `full` |
| Scrapy | one thread owns the scheduler, the per-domain state and the seen set; a 5 MB bound on live response bytes; a downloader-aware order | four owners in turn; no byte bound; round-robin | #2194 takes both rules |
| Crawlee | one promise chain per request; concurrency moved by host signals every 10 s; one Session per browser; a sampled comparison to choose the tier | governor admissions; a Session per browser context with its own egress; the comparison is of staged results and kept with the Run | ADR 0143 takes growth on demand and reuse |
| Firecrawl | a PostgreSQL queue and stateless workers, one page per worker process; capability from hosted engines | one process, many pages in flight | nothing for speed; its webhooks and nine SDKs are the lesson for the surface |
| Colly | a goroutine per request; a 64-bit hash as seen set; no state | bounds, exact identity, durable state | nothing |
| crawlee-rs, crawlberg, fastCRW | a fingerprint cache before an exact store; seven traits with in-memory defaults; HTTP first, the browser on evidence | SQL behind the seams; capabilities as settings, never Cargo features | Decision 1 weighs the third |
| Playwright | a generated protocol checked on both sides; `PageDelegate` with five adapters; a standing world and injected script; set-up and input sent together | a flat catalog call; no seam above CDP; a world per read; commands awaited in turn | N2, #1892, #1893, N6 |
| Puppeteer | one API over CDP and BiDi; waits as pollers in the page | CDP only; its check already loops in the page | N2's interface |
| Stagehand | one outline of the page with stable IDs serves all three verbs; `observe` returns a selector a program replays; v4 runs beside the page in an extension | no AI operation yet; promises a replay that verifies its target and a Verdict, which Stagehand lacks | specs #601 to #603 |
| browser-use | the model writes code in a kept interpreter; data stays out of the model | a catalogued operation with typed params; only the engine reaches the browser | nothing for the engine; it shows what no isolation costs |
| chromiumoxide, chromey | one handler owns the connection and every page's state; events typed and routed by session, then method; chromey batches writes and decides interception in the handler | the connection alone has an owner; events untyped, offered to every subscription | N2, N6, #2071 |
| agent-browser | a CLI per command and a daemon per session; references from an accessibility view; a written command is never resent | one engine behind every surface; no Effect journal built | ADR 0010's Effect journal; the MCP surface |

## 5. Performance

### 5.1 The measurements that exist

All are read in reports and specs; none was produced or re-run by this review (no build, test or benchmark ran). None was taken at `21fe3ef3d`: the newest predates the untangle pass (#2223, merged 2026-11-08), and its raw outputs are no longer on the machine.

| What | Foxhound | Competitor | Date, commit, machine | Source |
|---|---|---|---|---|
| Raw cell, pages a second | 995 | Spider 11,766 | 2026-11-06, `cc72b0f93`, Hetzner CCX43 | #2138's Problem |
| Raw cell, pages a second | 440.6 | Spider 11,902.7 | 2026-11-04, `8f2510fb0` | the newest complete `just compare` report (`code/tooling.md` §8.5) |
| Raw cell, instructions a page | 2.09 M | Spider 0.487 M (4.30 times) | 2026-11-06, `cc72b0f93` | #2176 |
| The same, with the writer's and the Permit's work, #2133 and #2134 at zero | 858 k (1.76 times) | Spider 487 k | a projection of 2026-11-06 | #2176: "this spec cannot reach Spider on instructions" |
| `foxhound.spider_instruction_ratio` in the Quality register | 22.799 | — | 2026-11-02, `f7aaaf802`; the register calls it stale | `TESTING.md:1475` |
| Browser cell, 1,000 pages, 16 at once | 86.5 s | scrapy-playwright 33.8 s, Spider 35.0 s | 2026-11-06 | #2139; projected "about 45 s" after #2139 alone |
| Extraction, instructions a page | 8.15 M (clean-up 4.73 M, main-content step 0.78 M, streaming pass 178 k) | Spider's pass 62 k | 2026-11-06, `cc72b0f93` | #2164 |
| Peak memory at 100 / 1,000 / 10,000 pages | 86.2 / 97.4 / 106.0 MiB; 21.1 / 21.6 / 21.7 with every cut of #2165 | Spider 18.3 / 22.1 / 52.3 | 2026-11-07, `64c31c0ec` and `5d900125e` | #2165 |
| Polite cell | 39.3 pages a second | Crawlee 40.7, Scrapy 39.4 | 2026-11-06 | `code/tooling.md` §8.2: the cell is bound by its 1 s delay |
| Counted work | 54 of 91 rows above their Cost contract, under Exceptions X1–X35 that expire on 2027-01-30; `F1.bytes_allocated` 234.45 against 2 (X3) | — | register at `95935d9b2` | `TESTING.md`'s Quality register |

Collie has no measurement of any kind: `just compare` has no Collie scenario and no arm for Playwright, Puppeteer, Stagehand or browser-use (`code/tooling.md` §8.1). The command counts in section 4.2 are read from code.

### 5.2 What the raw cell does and does not show

Verified in `xtask/` at `95935d9b2` and reported by `code/tooling.md`:

- **Its workload is 1,000 answers of 462 bytes over loopback, with no TLS and no network delay.** Wall time runs from the tool's spawn to its exit. Spider's trials last 0.080 to 0.090 s, about 0.020 s of it before its first request. A tool whose start, `hello`, `crawl.start` and `run.finish` take 85 ms cannot reach "at least Spider" on this cell whatever a page costs it. The cell measures a fixed start against a fixed start once the per-page work is small.
- **No cell runs Foxhound at its defaults** (`compare/foxhound.rs:263-283`): the raw cell forces `fetch.tier: http`, switches off robots.txt, Frontier learning, the Provenance log and the Block classification, sets a run-private Politeness with no delay, and `durability: off`. The owner decided on 2026-11-10 (`21fe3ef3d`) that "at least Spider" is read on a second cell at the catalog's defaults (#2175).
- **The default crawl is another path than the one measured** (`verified.md`, "The default crawl's path"). Under the default `fetch.tier: auto`, the first three requests of a Label on a domain run on `http` and then on `browser`, every HTTP hop is sent from inside the Session's browser, and each hop opens and closes a browser page of its own. With the default `frontier.learning` on, no document takes the streaming pass: each is parsed to a tree and run through the main-content step, measured at 0.78 M instructions a page on 2026-11-06, against Spider's 0.487 M for its whole page. The second cell will compare that path with Spider's plain HTTP loop.
- **Spider's arm is not Spider at its best:** its default features (`io_uring`, `tcp_fastopen`, `splice`, `numa`, `zero_copy`) are off and it runs the system allocator, while Foxhound's executable sets mimalloc (`xtask/compare-spider/Cargo.toml:16`; `goodfetch-foxhound/src/main.rs:13-15`). #2213 adds a row with Spider's default features; none adds an allocator.
- **Nothing fails on any of it today.** `xtask compare` "gates nothing" (`xtask/src/compare.rs:18-22`), `GATING` is `Informational` (`xtask/src/perf/budget.rs:40`), and `ci/perf-reference.toml` holds no revision, so the reference check reports "not run yet". The campaign's last step (#1931–#1933, `docs/agents/rollout-order.md` item 10) reads the figures, has the owner approve the ceilings and enforces `GATING`. Those ceilings hold Foxhound to its own figures (1.10 times what it measured); the ratio's row becomes blocking "at #1577's tuned figure" (`TESTING.md:1475`), whatever that figure is, not at 1.

### 5.3 The measurements missing for a claim of leadership

In the order they are needed:

1. **A measurement at today's `main`,** with an instruction profile of one page by module, kept in git. Every figure above is older than the untangle pass, and #2138's gate ("instructions a page down at least 30 %", read "on a fresh pair") needs a base that exists.
2. **Steady pages a second, apart from start-up.** The Proving ground already records a trial's curve in tenths (`compare/observed.rs:107-256`) and the harness already has a 100,000-page site (`--growth`). The acceptance of #2176 should read the slope between the first and the last tenth, and the 100,000-page cell, and report the start-up cost as its own row. The mandate lists start-up cost among the fundamentals; today it is folded into pages a second.
3. **Like-for-like cells, named as such, beside the default cell.** Three pairs: Foxhound `http` with learning off against Spider `crawl_raw` (the raw pair); Foxhound `auto` against Spider `smart`, Crawlee's adaptive crawler, pagesift's and fastCRW's automatic choice (the pair that matches the default); Foxhound's extraction against tools that write Main content (#2136 does this for Spider).
4. **Documents and a network that resemble a crawl.** Article-sized pages (#2136's variant; B1 already serves 1 kB to 1 MB), HTTPS with HTTP/2, and one cell under the Proving ground's network profile. With 50 ms of latency the result is decided by requests in flight and connection reuse, not by instructions a page; the campaign has no figure for either.
5. **Many domains.** The polite cell shows only its delay: three tools read 39 to 41 pages a second. A cell of 1,000 domains at each tool's default Politeness measures what Foxhound claims over Spider (per-domain Permits, fair turns) and what its per-domain queues cost (three walks per admission, `code/crawl-state.md` §5).
6. **A long crawl with the defaults on a site whose URLs vary by a parameter.** `rules_pairs` grows by one row per earlier page of the same path (`verified.md`), and neither the Frontier's benchmark nor its at-scale test fetches a URL with a query (`code/frontier-data.md` §5). Nothing measures learning at 10,000 pages of `/item?id=N`.
7. **The durable pair.** OpenSpider is the one Rust crawler with a durable SQLite crawl file (#2216); pagesift's server jobs are the other durable path. Scenario 2 has no competitor today.
8. **Collie's cells:** one ready click, a `fill` and `press`, a `goto` with a read, a Session's opening, and 16 Pages acting at once, against Playwright v1.65.0, Puppeteer 25.16.0, chromiumoxide v0.9.1, Stagehand core 3.7.3's locator click and agent-browser v0.42.0. Each cell reports CDP commands per action (counted), CPU per action and wall time per action. The AI operations can be measured only once built, and their model calls must go through the free tier (ADR 0076).
9. **Memory over the process tree at three sizes** (#2213, #2201 cover it).

### 5.4 What a gate would be

ADR 0134 says a Performance target never fails a change, and the campaign's closing tickets gate Foxhound against its own measured figures. Neither holds it against a competitor. If the owner wants leadership held by a gate, this is its shape; the choice is in the "Decision needed" block.

- **A fixed base.** One machine class (the rented Hetzner CCX43, dedicated cores), its kernel and governor settings recorded; every competitor pinned at a tag or commit (section 9's table); the Proving ground's seed; the pinned Chrome build; and a revision written into `ci/perf-reference.toml`, which is empty today.
- **Rows that can fail a merge: only those that do not vary with load.** Counted work already does (`just counts --prove` shows each of its 95 counters can fail). Instruction counts under Callgrind are of the same kind: the six Valgrind rows already pass within 0.5 % (`xtask/src/counts/register.rs:57-59`). So: `foxhound.spider_instruction_ratio` at most 1.00 on the raw pair; the extraction pair's ratio (#2136's row); CDP commands per Collie action; instructions per Collie action against Playwright's driver for the same action. `GATING` moves to `Enforced` for these, and `xtask compare report` returns failure on a missed row.
- **Rows that can fail a release, not a merge: timed ones.** Medians of 10 trials on the base machine at a 1-minute load under 4: steady pages a second on each pair of 5.3, the browser cell, peak memory at three sizes, Collie's wall time per action. A row passes when Foxhound's median is at least the best competitor's and a rank test over the trials does not say it is slower. `just release-ci` runs them before a publish, since a merge gate on a timed row would fail on a busy machine.
- **Cells.** Raw pair, default pair, extraction pair, many domains, durable pair, browser cell, long crawl with learning; Collie's five. **Competitors.** Spider (main row and its default-features row), Scrapy, Crawlee, the five Rust crawlers of #2212, Colly and a self-hosted Firecrawl for Foxhound; Playwright, Puppeteer, chromiumoxide, Stagehand, agent-browser for Collie. Colly, Firecrawl and every Collie competitor have no arm and no ticket today.
## 6. The campaign

### 6.1 Does each of the six specs move toward the target?

Yes, each one. None builds something the target would discard, with the exceptions in the last column.

| Spec | Moves toward the target? | Is its design right? | What would be written twice, and how to avoid it |
|---|---|---|---|
| **#1838** Shared paths at their Cost contracts | yes: each ticket takes one per-unit redo to its contract | yes. #1892 and #1893 give Collie what Playwright has as standing state (a kept world, a script sent once) without enabling `Runtime` | #1899 and #2069 are already narrowed and superseded by #2138 in their own texts. #1892, #1893 and #1895 put per-page state into `PageDriver` and `PageContext`; built before N2 they are moved once more |
| **#2138** memory-first Run state (ADR 0142) | yes: it is the move that matters most. One in-memory owner of the crawl's state, with nothing durable on a page's path, is what Spider, pagesift, Scrapy and OpenSpider each have (`competitors/spider.md` §4, `rust-crawlers.md` Q1, `scrapy-colly.md` A2); the Run-state batch written by a thread that only inserts rows is OpenSpider's writer; `full` as a setting keeps what none of them has | yes, with the three corrections of 6.2 | the lease, admit and settle lines of `delivery.rs` and the Frontier's page-path functions are rewritten here by design, once. If #2243's 1 % test fails, #2244 to #2246 and #2167 are redrawn; the order already runs that test first |
| **#2139** the browser pool (ADR 0143) | yes for growth on demand, recycling on memory growth and the Browser cache's record (#2177 to #2180) | #2178, #2179, #2180: yes. #2181 and #2182: the aim is right (Spider's background closer, Crawlee's page reuse); the design builds on a page's six tables | #2181 builds "the Session's tracker" as a set of closes and #2182 resets each table at release: both are written again once a Page has an owner. Build N2 first |
| **#2164** the extraction path | yes | yes: the streaming pass on the page's task is Spider's (`P:5169-5224`, `U:6544-6570`); the rule index filed by a selector's rightmost compound is Stylo's and uBlock Origin's; one tree, built once | #2187 rewrites what a served page holds, as N3 does: do them together. `TaskOwner::analysis` is changed here (#2189) and by #2165 (#2200): build #2200's pool before #2189 counts its hand-offs |
| **#2194** the byte count on waiting pages and the fair turn | yes: Scrapy's `RESPONSE_MAX_ACTIVE_SIZE` and its downloader-aware order are the references | yes | #2197 builds its index "where the queues are when this ticket starts". ADR 0142 says the Run state hides the per-domain queues; today they are `goodfetch-frontier`'s behind the engine's `Gate`. #2167 must say where they end, or #2197 is built twice |
| **#2165** peak memory | yes, and apart from the engine's structure: the allocator's huge pages, the thread counts, the link, the start-up | yes for the cuts. The thread defaults (2 workers, 4 blocking threads) were measured on 2026-11-07 on scenario 1 alone, before #2138 and #2164 move a page's pure work and its streaming pass onto the page's task; the spec lists them itself as "not verified" on crawls whose pages cost real CPU | nothing. Measure #2200's defaults last, on the final code, over the cells of 5.3 |

**What the six reach by their own figures** (all of 2026-11-06 and 2026-11-07, none re-measured): memory at or below Spider's from 1,000 pages (#2165: 21.6 MiB against 22.6); instructions a page at 1.76 times Spider's (#2176); the browser cell at about 45 s against 33.8 s (#2139). So the campaign as written reaches one of its three bars. N4 and N6 are where the code shows the two remainders to be; the base measurement of 5.3 will confirm or correct that.

### 6.2 Corrections to tickets

The full list, ticket by ticket, is `drafts/ticket-changes.md`. The ones that change a design:

1. **#2243: the outcome comes back through the loop's `JoinSet`.** The spec says a page "makes at most one round trip to the Run state's actor", over a channel, mailbox and reply path that are "all new". The delivery loop already owns its attempts in a `JoinSet` and learns of each end from it. Spider's loop gets a page's links as its task's return value (`W:9114-9138`), and pagesift's crawl future gets a page's document by `await` (`rust-crawlers.md` Q1): neither has a mailbox on that path. State the Run state as a value the loop owns by `&mut`, with the outcome and the keyed links as the attempt's return value, and keep a mailbox only for what a page asks while in flight: a redirect hop (#2246), a before-request Hook, a handler's enqueue. The row `F3.actor_round_trips` holds unchanged, and the 1 % test then measures only those asks.
2. **#2244 and #2167: name the interface that replaces SQL.** Add to #2167's acceptance: the Run state's interface and `goodfetch-frontier`'s admission name no `rusqlite` type, and their failures are the crate's own; `Gate`, `Gates::open` and `Journal` either leave the composition or are listed as staying with a reason; the per-domain queues' owner is named.
3. **#2169: learning needs a decision before it can be written behind.** N7 is its prefactor.
4. **#2181 and #2182: blocked by N2.**
5. **#2187: one decoder,** the engine's streaming one, and the fetch tier's whole-buffer decoders removed.
6. **#2195: the HTTP admission and ADR 0138.** Either the admission is given back before the analysis waits, now that the byte count bounds the waiting pages, or ADR 0138's note is amended to say it is held.
7. **#2175 and #2176: the cells of 5.3,** items 2 and 3: a steady-rate reading, the 100,000-page cell, and the like-for-like pairs named beside the default cell.
8. **#2178: rewritten after #2138 lands.** Its text names delivery lines that #2243 moves into the Run state's lease answer; its panic clause goes to N5.

### 6.3 The order

**On the one overlap asked about.** #2138 and #2139 rewrite the same lines of `delivery.rs` through two tickets, #2167's group and #2178. The planned order, all of #2138 first and #2178 after it with its blast radius run again, is right. Nothing is gained by interleaving them: #2243 moves the Session's draw into the Run state, so after it #2178 changes `goodfetch-session-pool` and the Run state, and `delivery.rs` hardly at all.

**The recommended order,** which keeps the planned one and places the nine reworks in it:

1. **A base.** Measure `main` as it is, keep the profile in git, land #2213. New ticket.
2. **Spec #1838's HTTP tickets** (#2133, #2134, #1896, #1886, #1888), as planned.
3. **N7,** then **spec #2138** whole, with corrections 1 to 3 and N5's ticket inside its group.
4. **N1.** #2138 has just removed part of the `Run` handle's surface; narrowing what is left comes before anything else is added to it.
5. **N2,** then **spec #1838's CDP tickets** with **N6,** then **spec #2139**.
6. **Spec #2164** with **N3** and correction 5.
7. **Spec #2194.**
8. **N4,** on a fresh profile.
9. **Spec #2165,** #2200's defaults measured last.
10. The rest of spec #1838, then #1577's closing tickets, with the gate of 5.4 if the owner chooses it.
11. **Features,** the SDK specs first. Before each feature spec runs, it is read against ADR 0140: its Shared path, its Cost contract, the module that owns its state.

Why N1 does not come before #2138: #2138 deletes several of `Run`'s methods and their callers, and a narrowing done first would narrow code about to be removed. Why N2 comes before the CDP tickets and not only before #2181: #1892's registry of worlds and #1893's kept script are per-page state, which N2 gives an owner.
## 7. Decisions for the owner

Four. Each gives the concept, what the competitors do, the options with what each gains and loses, and a recommendation with its sources. Everything else in this report is either a correction to a ticket or a rework whose design follows a rule already decided.

### Decision 1. What "at least Spider at the defaults" compares

**The concept.** On 2026-11-10 the owner decided that the raw bar is read on a second cell at the catalog's defaults (#2175, #2176), and the browser bar likewise (#2183). The code shows what a default crawl is (`verified.md`, "The default crawl's path"): under `fetch.tier: auto` the first three requests of a Label on a domain run on `http` and then on `browser`; every HTTP hop is then sent from inside the Session's browser, on a browser page opened and closed for that hop, so that the fingerprint and the cookies are the same on both tiers (ADR 0020); robots.txt is read and obeyed; and with `frontier.learning` on, every document is parsed to a tree and run through the main-content step to sign it. No cell has ever run this path. Spider's default, the other side of the cell, is a plain HTTP loop with robots.txt off, no per-domain Politeness and no page signature.

**What the competitors do.** Each has an automatic mode, and none makes it the path its speed claim rests on. Spider's `smart` fetches over HTTP and renders only when a score over the body says so (`P:8406-8657`). fastCRW fetches over HTTP and moves to a browser on evidence in the body. Crawlee's adaptive crawler runs a tenth of its requests both ways and compares (`adaptive-playwright-crawler.ts:319`); its default HTTP client imitates a browser's requests with no browser (`got-scraping`; `impit` in the Python port). pagesift learns the choice per path family. Firecrawl goes to the browser first. Only Goodfetch checks the cheap tier's result against the browser's own, and only Goodfetch sends its HTTP from the browser.

**Options.**

1. **Keep the decision as taken:** the default cell against Spider's plain loop. Gains: one headline. Loses: the cell compares a browser-backed, signed, polite crawl with a loop that does none of it; a miss says nothing about the engine, and by the code's structure (a browser page per hop, a tree and a main-content run per page) a pass is unlikely. That is a reading, not a measurement.
2. **Read each bar on a like-for-like pair, and report the default cell beside them.** The raw pair (Foxhound `http`, learning off, against Spider `crawl_raw`) carries "at least Spider" on the fundamentals. The automatic pair (Foxhound `auto` against Spider `smart`, Crawlee's adaptive crawler, pagesift, fastCRW) carries the default's bar. The default cell against Spider's plain loop is printed with what each side did not do. Gains: every claim is one a reader can check. Loses: three figures in place of one.
3. **Change the default so that it matches Spider's:** `fetch.tier: http`, learning off. Gains: the simplest cell. Loses: the default stops being the Product's own promise (the cheapest tier whose results match the browser's, ADR 0020; learned rules, ADR 0005).

**Recommendation: 2,** and one ticket beside it: under `auto`, a Session keeps one page for its HTTP hops in place of opening one per hop. That is the reuse ADR 0143 already decided for a crawl's pages, applied to the engine's own; it removes work and changes no guarantee. Sending `auto`'s HTTP through the `wreq` transport, which is built and wired into no Run, would remove the browser from plain sites altogether, but it replaces ADR 0020's "the same fingerprint and cookies on both tiers" with an imitation and a cookie hand-over: consider it only if the automatic pair is still missed after the measurement. Sources: the verified code path; `code/fetch-transport.md` W5; `competitors/spider.md` §4, `crawlee.md` D, `firecrawl-crw.md` D, `rust-crawlers.md` F1; ADRs 0020, 0143.

### Decision 2. Whether leadership is held by a gate

**The concept.** A Performance target never fails a change (ADR 0134). The campaign's last tickets (#1931 to #1933) enforce ceilings set at 1.10 times Foxhound's own measured figures. So a merge can fail for getting slower than Foxhound was, never for being slower than a competitor. Nothing at all measures Collie.

**What the competitors do.** None gates against a competitor in its own repository. Spider's benches time live sites and its README states its rank without a method (`competitors/spider.md` §5). pagesift publishes a harness against Spider, and its newest report is behind Spider on throughput. Playwright and Puppeteer hold no benchmark. A gate against named competitors at pinned versions would be Goodfetch's own practice.

**Options.**

1. **As decided:** targets are reported, ceilings hold Foxhound to itself. Gains: no merge fails on another project's release. Loses: "above its competitors" stays a statement nobody checks.
2. **Two kinds of rows** (section 5.4). Rows that do not vary with load can fail a merge: instructions a page against Spider on the like-for-like pairs, at most 1.00; CDP commands per Collie action; instructions per Collie action against Playwright's driver. Timed rows, pages a second and wall time per action, can fail a publish, on the base machine, by medians and a rank test. Gains: the claim is held where it can be held without noise. Loses: a competitor's new version can turn a row red; the pinned versions make that a deliberate bump.
3. **Every row can fail a merge.** Loses: timed rows fail on a busy machine; the gate would be switched off within a week.

**Recommendation: 2.** Sources: the six Valgrind rows already pass within 0.5 % (`xtask/src/counts/register.rs:57-59`), so instruction counts are fit for a merge gate; `just counts --prove` shows what a provable row is; a timed row needs a quiet machine and a median of ten trials by the specs' own acceptance text (#2138: "1-minute load under 4", "10 trials"), which is why timed rows belong to a publish.

### Decision 3. Whether the nine reworks join the campaign

**The concept.** Section 3 lists nine reworks no ticket holds. Four are structural (N1 the `Run` handle, N2 the owners of a Session and a Page with the seam above CDP, N3 the served page, N5 typed failures and holdings); two carry the speed the six specs leave on the table by their own figures (N4, N6); one is a defect of scale in a default feature (N7); two are a decision and small items (N8, N9). The campaign's specs each stay on one measured path, and none describes these.

**What the competitors show.** Spider is the case of leaving structure for later: one `impl` of 13,437 lines, eleven textual copies of the crawl loop that have drifted apart, 129 Cargo features that change types (`competitors/spider.md` §4, weak points 1 to 3). Playwright is the case of the seam built early: one `PageDelegate`, five browsers, the waiting logic written once (`competitors/playwright-puppeteer.md` A4).

**Options.**

1. **The campaign as written, then Features.** Gains: nothing is added before the six specs end. Loses: #2181 and #2182 are built on tables that N2 replaces; the feature specs each add to `Run`, `PageDriver` and `PageContext` as they stand; two of the three bars are missed with no ticket owning the remainder.
2. **All nine, in the order of section 6.3.** Gains: every later spec builds on the target structure; each remainder has an owner. Loses: Features start later.
3. **Only what blocks a ticket about to be built:** N2 before #2181 and #2182, N7 before #2169, N5 inside #2138. Gains: no ticket is built twice. Loses: N1, N3, N4 and N6 stay open while the feature specs run over them.

**Recommendation: 2.** It is the mandate's own reading: "Rebuild the foundations; do not patch around them", "deep modules with small interfaces", "no allocation, copy, lock, transaction or parse on a page's path that the design does not need". Sources: section 3's evidence; the campaign's own projections in #2176 and #2139.

### Decision 4. What Features build first

**The concept.** After the campaign the order says "Features". By the code, a program can hold no `Page`, `Session`, `Locator` or `Crawl` in any language, and 9 of the 286 tickets of the SDK and surface specs (#604 to #611) are closed. Each place where section 4 finds Goodfetch above its competitors is in the engine; none can be reached from a program.

**What the competitors do.** Each ships its surface first and deepens behind it: Playwright's client objects over a generated protocol, Stagehand's three verbs on one page object, Crawlee's crawler classes, Spider's `Website`.

**Options.**

1. **The SDK page API and the crawl's handler objects first,** in TypeScript, then Python and Rust from the same generated layer. Gains: what is built becomes usable and comparable; Collie's cells of 5.3 can run through the surface a user has. Loses: the AI operations, Sinks and Plugins wait.
2. **The AI operations first** (specs #601 to #603), since that is where Stagehand and browser-use stand. Gains: the family comparison. Loses: they would land on an engine nobody can program, and their cells need the page API anyway.
3. **In tracker order.**

**Recommendation: 1.** Sources: `code/surfaces.md` §7; `verified.md` (SDKs today); section 4.3.
## 8. What could not be verified

1. **Nothing was built, run or measured,** by the rule of this review. Every count of work per page or per action is read from code. Every performance figure is quoted from a spec or a report dated 2026-11-02 to 2026-11-07; none was taken at today's `main`, and the raw outputs of the 2026-11-06 measurement are no longer on the machine.
2. **Statements marked R were read by reading subagents under my briefs, not by me.** I re-read the code for the statements in `verified.md` and for no others. Not re-verified, among those the verdict uses: the per-page counts of `traces/http-tier-page.md` (the URL parsed 8 times, the headers copied 7 times), the 37 commands and about 20 tasks of a browser page, a page's six tables and the five sites that empty them, the 316 references to `Run`, the 52 methods of `PageDriver`. Each "read, not run" in the text (a possible leak of served browser pages, a possible wait cycle in the Daemon's handover, a request dispatcher that ends silently, a cursor rule learned with learning off) is a reading of control flow that no test has reproduced.
3. **The growth of learning's evidence** (N7) is verified by reading `pairs` and `judge`; it was not run, and I did not prove that no bound applies upstream on every URL shape.
4. **Ticket coverage.** "No ticket covers it" rests on a search of the 1,510 sub-issue titles of the open specs and on `gh issue list --search` for the phrases named in `synthesis-notes.md` and `verified.md`. An issue that covers a gap in other words may exist.
5. **The feature specs.** #588 to #611, #1836, #1937 to #2023 were read as digests of their bodies and their tickets by title. Section 2.4 does not judge their designs ticket by ticket.
6. **The untangle pass's final report** was not found: its worktree no longer exists. `untangle-impact-20261108/` and the assessment's `code-health.md` were read in its place.
7. **Competitors.** Each was read from its own code at the tag below, from local clones; nothing of theirs was run, and their dependencies were not read (queuelib under Scrapy, `got-scraping` under Crawlee, most of chromey beyond its handler). Every performance figure of theirs is their claim. Neither Exa nor the web was used: Exa was not available in this session, and the clones made a search unnecessary, so nothing newer than each clone's commit date was seen and no aggregator was cited.
8. **`understanding.md` §7, items 2 and 5,** are settled by the code and not edited there: the CPU pool is permits over Tokio's blocking pool, and the Run's and the engine's transition tables are built.
9. **`docs/throughput.md:27`** ("the demand plan runs no clean-up"), which a peer session reported as stale, was not checked against the code.
10. **macOS and Windows:** no behaviour was checked on either.

## 9. Sources

**Code.** `goodfetch/goodfetch` at `95935d9b2` for every code map and trace; `main` at `21fe3ef3d` for the ADRs and `docs/agents/`; the two differ in eight document files. Navigation: the LSP first (rust-analyzer answered `documentSymbol`, `workspaceSymbol` and `findReferences` on the checkout), `rg` for text, settings and counts, said where used.

**Competitors,** each a shallow clone under `/mnt/HC_Volume_107255002/review-clones/` (1.1 GB; it can be removed once this review is delivered):

| Project | Tag or branch | Commit | Commit date |
|---|---|---|---|
| spider-rs/spider | v2.53.9 | `e4b53c5b` | 2026-09-05 |
| spider-rs/chromey | 2.58.2, the registry copy Spider builds with (the clone's v2.46.39 is older) | — | — |
| scrapy/scrapy | 2.20.0 | `4a421e45` | 2026-11-06 |
| apify/crawlee | v3.18.2 | `78da0622` | 2026-09-29 |
| apify/crawlee-python | v1.11.1 | `6ffb48fe` | 2026-11-05 |
| firecrawl/firecrawl | v2.11.0 | `ef12eb36` | 2026-06-18 |
| gocolly/colly | v2.2.0 | `fe55a16e` | 2025-03-27 |
| apify/crawlee-rs | default branch | `07dd6329` | 2026-11-09 |
| YOLOW92/pagesift | v1.2.4 | `07a7053e` | 2026-11-09 |
| wojcikdominik/openspider | v1.0.0-beta.3 | `2e899dc9` | 2026-11-08 |
| fastcrw/crw | v0.43.1 | `ec4847fa` | 2026-11-09 |
| xberg-io/crawlberg | v1.13.0 | `abbe5965` | 2026-11-06 |
| browserbase/stagehand | stagehand-server-v3/v3.7.7 (core 3.7.3) | `e11bbe55` | 2026-10-23 |
| browserbase/stagehand | default branch (sdk-ts 4.4.0) | `4b0dc711` | 2026-11-09 |
| microsoft/playwright | v1.65.0 | `a1f35e19` | 2026-11-05 |
| puppeteer/puppeteer | browsers-v3.2.6 (puppeteer 25.16.0) | `a207faf5` | 2026-10-22 |
| browser-use/browser-use | 1.0.0 | `070be981` | 2026-11-09 |
| mattsse/chromiumoxide | v0.9.1 | `a7e2bb83` | 2026-02-25 |
| rust-headless-chrome/rust-headless-chrome | 1.0.22 | `0a5c307a` | 2026-06-11 |
| vercel-labs/agent-browser | v0.42.0 | `e7519957` | 2026-11-09 |

**This review's working files** (from the 2026-11-10 review bundle; key synthesis promoted here):

- `report.md`: this report.
- `understanding.md`: Part 1, the project as its documents describe it.
- `verified.md`: what I verified myself in the code, apart from what I read in reports.
- `digests/`: 23 digests of the ADRs, the specs and their tickets, `TESTING.md`, the docs, the wiki and the assessment.
- `code/`: 16 code maps, one per slice of the workspace. `traces/`: three paths end to end (a page on the `http` tier, a page on the `browser` tier, a Collie click).
- `competitors/`: eight readings of the twenty projects above.
- `drafts/`: two draft ADRs, one draft spec, and the list of ticket changes.
- `decision-log.md`: the decisions taken while reviewing. `specs/`, `tickets/`: the issue bodies as read. `briefs/`: the readers' briefs.
