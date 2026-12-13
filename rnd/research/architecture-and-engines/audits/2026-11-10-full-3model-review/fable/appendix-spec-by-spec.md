# Appendix: spec by spec

Each open spec, as its reader judged it, with the lines per ticket. Taken verbatim from `notes/ref-*.md` and `notes/spec-*.md`.

## ref-1838-1577-2212

### #1838, Shared paths at their Cost contracts

- **Delivers:** brings the paths outside the page path (C1 to C5, E1 to E6, F3, F4) to their Cost contracts and removes their Exceptions, with three behaviour changes: the CDP command log becomes a setting that is off, the Audit log prunes on a timer, the Run trace flushes at bounded points. 25 open tickets.
- **Verdict: split and merge.** Keep the register. Fold each path's tickets into the spec that rewrites the path's owner module (#2256 for C1 to C5, #2138 for F3, E5 and E6). What is left, the engine's services (E1 to E4, F4, the two lints, #2106, #2132), is one small spec that no rewrite touches and that can run now.
- **The three facts:**
  1. By my count at this commit, 54 of the 91 rows of Counted work read over their Contract; all 33 Exceptions expire on 2027-01-30; the order runs this spec 12th of 14.
  2. Three rewrites land between these tickets' writing and their build. #2069 and #2135 already ended in other tickets. Spec #2138 says itself that #2133 "edits `Positions`, staging and the links admission that #2167 then replaces". Spec #2256 moves a Page's reads to an owner under "counters do not rise" and leaves the registry of worlds to #1892, "later written as fields of this value" (#2271).
  3. A row counts the event it names. `F1.selector_compilations` reads 0.077 while every page looks up each rule's selector by its text in a concurrent cache and tests each element against each rule in turn (`crates/goodfetch-clean-up-rules/src/removal.rs:104-122`, `:139-146`). `F1.bytes_allocated` reads 234.45 against a Contract of 2 and gates nothing (`TESTING.md:1447`, X3).

- **Right for the goal?** In part. No competitor's user asks for a register; ADR 0140's own survey found that only Scrapy gates per-unit work in CI, and that Playwright and Puppeteer register their utility world once and call their injected script by handle. C2 and C3 catch Collie up with them; E2 and E4 (an Audit entry, a governor sample) are no page's work and move no figure a user sees.
- **True to the code:** a world made per read (`crates/goodfetch-page/src/driver.rs:1522-1545`), the script's source sent per call (`driver/world.rs:18`), every Limit read per charge (`crates/goodfetch-engine/src/ledger/charging.rs:343`), the Scope read and its globs counted per links batch (`crates/foxhound/goodfetch-crawl/src/enqueue/links.rs:575-580`), the command log's folder made and file opened per batch (`crates/goodfetch-page/src/trace.rs:113-130`): all hold. Stale: "deep-copied once" (`E1.deep_copies` reads 0.208), "a store opener" (it exists), the run "third", the flush "at a group commit".
- **The split of nine early and sixteen late:** the early nine are the right ones by who waits for them. What is wrong is the late sixteen: nothing in the code holds the engine's services back to step 12, and the tracker holds no edge that keeps #1891 after #2264, which rewrites the connection it changes; only the step's number does.

### #1577, the optimization pass

- **Delivers:** merged on 2026-11-07 (#2074). Three closing tickets stay open: #1931 reads the figures and proposes ceilings, #1932 is the owner's approval, #1933 commits them and sets `GATING` to `Enforced`.
- **Verdict: change.** Split the closing: a ratchet on Foxhound's own figures now, the approved ceilings last.
- **The three facts:**
  1. `GATING` is `Gating::Informational` (`xtask/src/perf/budget.rs:40`), `ci/perf-reference.toml` pins no revision, and `xtask perf` holds no Callgrind benchmark of a whole crawl: `crates/foxhound/goodfetch-foxhound/benches/` holds `heap.rs` and `startup.rs` only.
  2. During the refactor every pull request but a spec's merges on the quick gate, which runs neither `perf` nor `just counts` (`TESTING.md:530`). The relays of steps 2, 5 and 7 are such pull requests.
  3. X1, X3, X4 and X5 name #1577 as what removes them and are still open after its merge. #1931's first criterion, "Every Exception #1577 owns is gone", has no ticket that builds it: spec #2138 keeps X4 ("their Exception X4 (3.385 and 1.539 today)").

### #2212, `just compare` measures Spider honestly

- **Delivers:** Spider's arm without the 4,096-page ring, PSS beside RSS, five more Rust crawlers as arms, and four measurement tickets (a base run of `main`, Collie against Playwright, 1,000 polite domains, a TLS and HTTP/2 scenario at 20 ms). 13 open tickets.
- **Verdict: change.** Keep the arms. Before any acceptance reads the bar, fix what the bar measures: the site, the timing window and Spider's subscription. Split #2213.
- **The three facts:**
  1. Pages per second is the site's pages over the tool's whole process lifetime (`xtask/src/compare/report.rs:177-179`; `trial.rs:752-759`), on 1,000 pages whose median is 294 bytes.
  2. On the raw cell the arm's subscription serves nothing the comparison reads (`xtask/compare-spider/src/main.rs:9-11`, `:127`).
  3. The benchmark meant for the world, `bench/` of spec #152, is a README today; its tickets sit in Features and name none of the five new arms.
- **True to the code:** the sampler sums the tree (`xtask/src/compare/sampler.rs:94-103`, `:144-152`), reads `statm` and no PSS (`:115-116`), the peak is the tree's or the largest process's (`report.rs:188-195`), threads at peak are shown (`report.rs:693`), the arm subscribes at 4,096 (`xtask/compare-spider/src/main.rs:127`): all hold.

## ref-2138

### #2138, memory-first Run state: 17 open tickets

**Delivers:** the crawl's Frontier, Leases and Permits in memory behind one actor; the run file written in batches (1,000 attempts, 1 s or 8 MiB), `full` as the per-attempt opt-in; a spill; Delegations for the shared Politeness.

**Verdict: keep the architecture, change the plan** (tracer first; #2168 and #2169 re-cut; #2176 re-based; crash cases added).

**Facts that drive it:**
1. The delivery loop awaits the writer or the Politeness actor in line at six places for each lease and each settled group (`delivery.rs:1601`, `:1677-1703`, `:1275`, `:1384-1386`, `:1288`, `:1291`). Removing those awaits is the gain. The actor adds no hop Spider does not pay.
2. The batch still writes every row, on one thread. Nobody has measured what a batch's rows cost.
3. Seven tickets are built "still file-backed" before memory becomes the truth, and the first figure at `batch` is read by the last ticket.

**The five questions, in short:**
1. **Architecture.** Right, and reachable on the raw cell only by spending cores: with the writer and the Permit at zero, #2176's own arithmetic leaves 858 k instructions a page against Spider's 487 k (1.76 times). At Spider's rate that is 4.1 to 6.5 cores against Spider's 2.3 to 3.7 (computed from the quoted figures). The lead then holds on a 16-core host and not on a 4-core one. The serial stages left are the actor (cheap, as Spider's loop) and the writer thread (unknown, finding 4). A sharded owner is the next step if one owner ever saturates; a shared set under a lock and an append-only log buy nothing at these rates. Do not take #2243's "one `FuturesUnordered`" pointer for page work: it runs every page's CPU on the owner's thread, a cap of about 1,800 to 2,900 pages a second at 858 k instructions (computed). **#2167 measures nothing about the actor any more:** the test moved to #2243, and the spec says both ("The test is taken in #2167", then "taken in #2243").
2. **Tickets against the code:** table below.
3. **Order:** breadth first; no tracer (finding 1).
4. **Left out:** findings 6, 8, 9, 11, 16.
5. **#2176:** proves little beyond the cell (findings 3, 4, 5).

**Ticket by ticket** (statements checked hold unless said; "PR prose" = a criterion no test proves):

| # | Checked in code | Acceptance | Size, edges |
|---|---|---|---|
| 2166 | five closure forms `run_state.rs:703-810`; journal rows decided in memory `queues.rs:598-625`; `set_keys` `work_items.rs:681-688`; push ignores its connection `push.rs:62-64` | provable | engine + 2 call sites. Its "barrier seals the batch in progress" needs the seal hook #2168 builds for Checkpoints: build it here |
| 2243 | `delivery.rs:391`, `:476`, `:1078`; pool lent `:986-997`, `:1653-1703`; lock at `:1664` | 1 % test undefined (finding 7); "no lock" is review | rewrites `delivery.rs`; waits on harness ticket #2213 |
| 2244 | `links.rs:194`; `admit.rs:176`, `:188`, `:216`, `:233`, `:235` all take the connection | provable | leaves the Scope and rules design "to the implementer"; with learning once a batch, a snapshot swapped per batch is the answer: say so |
| 2245 | `links.rs:243`; `lease.rs:281` replays; `delivery.rs:1899` | provable | shares the actor's message type with #2246, run them in turn |
| 2246 | `gate.rs:671`, `:803` | provable | 2 crates |
| 2285 | `delivery.rs:493-501` | provable | small |
| 2286 | `delivery/politeness.rs:99-103` reads `details["error"]` | provable | 2 crates |
| 2167 | `delivery.rs:1818`; lock claims partly wrong (finding 14) | 4 of 11 are PR prose; its model test's seal and crash steps are empty until #2168 | closes the group |
| 2168 | `runs.rs:6555-6563`; `run.rs:1069`; `slices.rs:187-200`; `checkpoint.rs:1-14` | `F2.page_waits = 0` unreachable here (finding 2) | too large: protocol, resolver, both SDKs' models, writer, crawl, reclaim; 2 owner questions open |
| 2169 | `admit.rs:216-226`; citation miss above | depends on open points | three tickets (finding 2) |
| 2170 | `PermitRule` takes `&Connection` `politeness.rs:172-186`; `transact` `:668` | provable | 3 crates; needs nothing of #2167 (finding 12) |
| 2171 | `in_memory` `politeness.rs:441-474`, one caller `runs.rs:1767`; take per admission `admission.rs:486-489` | provable | misses second copies (finding 9) |
| 2172 | `take`/`give_back` `politeness.rs:541-631` | 4 criteria for the whole protocol; none for "written when learned" or the lazy give-back | split: one-Run Delegation; the engine's actor |
| 2173 | wake endpoint `politeness.rs:11-14`, `:77` | thin (finding 10) | should not block #2176 (finding 12) |
| 2174 | `test-support/models/run-fencing/` exists | provable | comes after the code it should guide (finding 10) |
| 2175 | `matrix.rs:240-245`, `:286-310` | story 49 has no bar (finding 13); "10,000-page trials" built by no ticket | waits on #2169 for no reason of its own |
| 2176 | `matrix.rs:240-245`; `TESTING.md` rows by script | finding 3, 4, 5 | measurement |

**Ticket verdicts:**
- #2243: update: 1 % test redefined, taken on the tracer.
- #2166: update: owns the seal hook; says a batch holds each dirty row's final state; lists the 40 call sites as row, barrier or closure.
- #2168: split: (a) presets and settings, no blocker, in parallel from the start; (b) batch behaviour, clean stop, barriers; (c) reclaim rule and Collie's default.
- #2169: split and reorder: memory Frontier before or with #2168(b); eviction and spilled reads; learning written behind.
- #2170: reorder: drop the #2167 edge; #2171 takes an edge on #2245.
- #2171: update: second copies.
- #2172: split; #2173: update; #2174: reorder before #2168(b).
- #2175, #2176: update (findings 3, 5, 13).
- create: the tracer; the Politeness model; the long, link-heavy and many-hosts cells.

## ref-2164-2194-2165

### #2164, the extraction path: change

- **Delivers:** a rule index and a per-host rule cache for the clean-up, a body decoded and read chunk by chunk, one hand-off to the analysis pool per page, and `extraction.readability: single_attempt`. 10 open tickets; #2136 builds the cell, #2184 the benchmark B4, #2191 reads the bar.
- **Verdict:** keep the index and the cache; re-scope the streaming half; add the main-content step's own waste; move #2288 out.
- **Three facts:**
  1. At the defaults the streaming pass never runs: `frontier.learning` is on (`crates/goodfetch-protocol/src/foxhound/frontier.rs:765-769`), so `signs` is true (`crates/foxhound/goodfetch-crawl/src/delivery.rs:688`) and `StreamReaders::of` answers none (`crates/foxhound/goodfetch-fetch-tier/src/untouched.rs:166-168`). Three tickets (#2187, #2188, #2189) tune a path only a Run with learning off takes.
  2. The spec's own benchmark looks away from the path's two largest repeated costs: #2184's fifth criterion says "B4 does not report `F1.parses` or `F1.readability_runs`", while the spec says a B4 page "parses a page twice (Exception X1) and runs the main-content step twice".
  3. The measured profile (clean-up 4.73 M of 8.15 M instructions) is from `origin/spec/1577` on a synthetic page and "not measured again since"; readability's 0.78 M is per run, and a default Run that asks for text makes two.
- **Tickets against the code** (statements checked at this commit; all true unless said):
  - **#2136** (7 checked, e.g. `xtask/compare-spider/src/main.rs:40-47`, `xtask/src/compare/matrix.rs:134`): update. Its bar bullet ("whether or not that competitor's output passes") and the owner's amendment below it ("among the competitors whose trials passed ... its output check") disagree in one ticket; rewrite the bullet. Add the quality cell (finding 6).
  - **#2184** (`xtask/src/counts.rs:115`, `:182`, `:544-550`): update. Its fifth criterion hides the two rows the extraction path most needs (finding 5).
  - **#2185** (`removal.rs:108-122`, `:139-146`, `:177-220`): keep. Provable, one leaf crate, the right size.
  - **#2186** (`filter_set.rs:11-13`, `cosmetic.rs:41-52`, `rules.rs:92-104`): split. It holds the generic set, the host cache, a setting, a build-script census, the governor's `critical` and Collie's Sessions. It has no edge to #2185 though both rebuild `PageRules` and "the index is built with the rule list it indexes": add #2185 before #2186.
  - **#2187** (`driver.rs:764-771`, `:830-855`; `charset.rs:149-156`, which copies a UTF-8 body whole; `tiers.rs:413-416`): split. Streaming content decoding, streaming charset decoding, the body kept once across the page crate, and a zstd window verdict are four changes; the last changes behaviour. It covers the whole-body decode on an async worker (`driver.rs:679`); the copy of each chunk into a `BytesMut` sized from nothing (`driver.rs:764`, `:771`) is in no criterion.
  - **#2188** (`stream.rs:85-97`, `:609-614`; `use_signals.rs:494`): hold until finding 1's figure.
  - **#2189** (`untouched.rs:165-168`, `:531`; `tiers.rs:1643-1647`): update (findings 8 and 10).
  - **#2190** (`pages/clean_up.rs:146-162`; `extractor.rs:171-199`; `readability.rs:447-455`): keep; note that `retry` stays the default, so it changes nothing a default Run pays.
  - **#2191** (`Cargo.toml:96`): update. Its cell runs with learning, Block classification and the Provenance log off (`xtask/src/compare/foxhound.rs:267-273`), so "at its defaults" is not the product's defaults; add a row at them.
  - **#2288** (`tiers.rs:1860-1866`; `attempt.rs:901`, `:936`): reorder (finding 11).

### #2194, analysis backpressure and host fairness: change, and split its order

- **Delivers:** `crawl.analysis.max_pending_bytes` (16 MiB), `crawl.analysis.budget_scope`, `crawl.domain_order: fewest_in_flight`. 3 open tickets, no acceptance ticket.
- **Verdict:** keep both ideas; fold #2197 into spec #2138's admission group; correct what the default budget bounds; split #2195.
- **Three facts:**
  1. Under the default scope `waiting` the worst case the Problem Statement names is unchanged: 16 Leases issued at 0 pending bytes may each bring 64 MiB. The spec's own criterion is "never exceed `crawl.analysis.max_pending_bytes` plus the bodies in flight".
  2. The count runs "until their attempt releases them", handler included, so it is a second concurrency limit in bytes on a handler that waits on I/O, not a signal that "analysis lags".
  3. Where the domain order lives after step 3 is undecided: "none of the five tickets names the queues or the engine's `Admission`, so where they live when this spec's tickets start is read from the code then" (spec #2194, Modules).
- **Tickets against the code:**
  - **#2195** (`chain.rs:359-365`; `tiers.rs:1051-1053`; `attempt.rs:936`, `:1537`): split (findings 7 and 13). A setting, a counter with a `sync` module and loom test, a guard, two metrics, a model test, a B1 cell and a repair of the fetch chain are one ticket today.
  - **#2196** (`driver.rs:769`, `:775`, `:800`): keep. Its edge to #2187 is right.
  - **#2197** (`queues.rs:401`, `:417-424`, `:494-510`): reorder (finding 9). "No more than its share of the slots" needs a number a test can hold.

### #2165, peak memory: split, and reorder its build half to right after step 2

- **Delivers:** huge pages off, a profile-guided, hot-ordered static-PIE, lazy start-up, the C code on mimalloc, 2 Tokio workers and 4 blocking threads by default, with a bar of about 21 MiB against Spider at 100, 1,000 and 10,000 pages. 8 open tickets.
- **Verdict:** keep the build cuts and run them early; do not adopt the thread defaults or the profile on scenario 1's evidence; replace the bar.
- **Three facts:**
  1. Every figure is scenario 1 at 16 in flight (`xtask/src/compare/trials.rs:22`, `xtask/src/rss/crawl.rs:31`) on loopback; no cell of the refactor campaign measures 256 or 1,000 in flight (dump search: only spec #152's `bench/`, a Features spec, has "concurrency at 1, 8, 64 and 256").
  2. The profile and the order file are trained on scenario 1 and accepted on scenario 1 (#2203: "Scenario 1's median wall time with the profile-guided build is at least as fast as the plain build's"); scenario 1 switches off learning, Block classification, the Provenance log and robots.txt, so the default Run's code is the profile's cold code.
  3. Stories 1 and 3 still say "about a third of today's" and "fit in about 33 MiB" while the Solution says "about a fifth of today's: about 21 MiB": the stories predate #2198.
- **Tickets against the code:**
  - **#2199** (`allocator.rs:21-35`; `executable.rs:392-393`; `children.rs:66-70`): keep, early. Provable from `/proc`.
  - **#2200** (`tasks.rs:147-166`; the three builders; `catalog/setting.rs:16-20`): split (finding 8).
  - **#2201** (`trials.rs:20-29`; `xtask/src/rss/crawl.rs:31`): reorder to before step 3's acceptance (#2176), which is otherwise read on the host's gnu build at one size.
  - **#2202** (`ci/musl/cargo:24-35`): keep, early. Its "today it is `ET_EXEC`" is unread, as it says; its first step reads one.
  - **#2203** (`Cargo.toml:618-630`): update (finding 3).
  - **#2204** (`executable.rs:392-394`; `crawl/src/code_free.rs:169`, `:189`): split in three (the keychain, the command line, the schema): three owner modules, and its "Open design point" leaves what `config explain` shows to the implementer, which is a decision, not a criterion.
  - **#2205**: update (finding 4).
  - **#2208** (`Cargo.toml:288`; `main.rs:14-15`): keep. Its first criterion has no tool in the repository, as it says: name the method first.

## ref-2255-2256-2139

### #2255: a live Run is an identity and one value per power (9 open tickets, none closed)

- **Delivers:** a read-only identity behind one `Arc`, seven power values, a start's disk work beside the registry's loop, and no `Run` parameter outside the page crate (114 parameters in 24 files; counts confirmed: 11/2, 71/13, 32/9, page 109/31).
- **Verdict: change.** Keep the identity (#2257), the rule and #2258. Replace "a function takes the identity and the powers it uses" by "the identity, and one named record per domain" (finding 3). Answer #2299 now (finding 2). Do not make the page crate's tracer wait for it (finding 8).
- **Three facts:**
  1. Callers mostly read the identity. Calls on a `Run` by text: crawl crate 141, of which 113 are `id`, `clock`, `metrics`, `point_in_time`, `settings`, `spawn`, `cancellation`, `stopping`, `folder`; fetch tier 88, of which 79; page crate 289, of which 231. Powers are used at a few hubs.
  2. The powers are not independent values: charging needs the writer's place, the epoch, the Limits' clock, the task owner, the stop signal and the registry's commands (`runs.rs:2463-2470`, `:2507`, `:2525-2529`); the Run trace needs the task owner, the Secrets' mask and the metrics (`:1913-1921`).
  3. It moves no page per second and no action's latency. What the goal gets: cheap clones on hot paths (`interception/pipeline.rs:302`, `:317` clone a `Run` per paused request), 30 feature specs that stop editing one `impl`, and Run starts that no longer queue behind each other.
- **Ticket statements checked (all true):** #2257 (`runs.rs:5295-5297`, `:5041`, `:6004-6009`, `:2057-2065`, `runs/outcome.rs:15-17`); #2297 (`:2093-2540`, `:1260`, `:1669-1689`, `:2521-2531`, `:4982`); #2298 (all eleven); #2299 (all fifteen; `store_body` 3 + 2 callers confirmed); #2258 (`:4130-4133`, `:4935`, `:4952`, `:4982`); #2259 (`composition.rs:239`, `:246`); #2262 (no caller of the four methods in the three crates).
- **Tickets:**
  - #2299: update: answered below; drop `needs-info`.
  - #2297: update: say charging's value holds the writer and the stop; else "taken without a `Run`" hides a second wide value.
  - #2258: update: widen to every disk await of the loop (finding 11).
  - #2260: update: state the crawl's record of a live Run as a named struct and forbid tuple-packed parameters.
  - #2257, #2262: update: post allocations per page opened and per paused request before and after (finding 13).

### #2256: a Session, a Page and a browser each have an owner (19 open tickets, none closed)

- **Delivers:** a task-owner tree Run → Session → Page and Run → browser; one reader per Page; verdicts answered where the event is read; a click's input pipelined; one module naming CDP; the `Run` handle removed. No operation changes except `page_events_lost` closing the Page.
- **Verdict: keep the design, change the plan.** Take the tracer out from behind #2255, give it a timed reading, fold #1892 into #2271, state the missing connection primitive, complete two lists, and make the 4,096 a setting.
- **Three facts:**
  1. The actor hop is not where latency goes. An action sends at least four CDP commands; a hop is two task switches. Collie loses to Playwright today where it awaits serially what Playwright pipelines: a page's set-up (`driver.rs:948-988`, six awaited sends, then `Fetch`, `DOM`, `CSS`, the runner bundle and auto-attach; Playwright sends them in one `Promise.all`, `microsoft/playwright@v1.65.0 packages/playwright-core/src/server/chromium/crPage.ts:498-587`) and a click (`driver.rs:1122-1129` against `…/server/input.ts:275-285`). The rework fixes the click and defers the set-up.
  2. Per event the rework removes work: seven wakes become one, and the connection's visit of every subscription of the browser (`connection.rs:523-549`) becomes one lookup. It adds no hop: the owner is the reader.
  3. It fixes a real hang: `pipeline::dispatch` leaves its loop on any end of its subscription and only clears its table (`pipeline.rs:240`, `:328-329`); requests Chromium had paused stay paused.
- **Ticket statements checked (all true):** #2264 (five of six; the two test lines not opened); #2265 (all eight; list incomplete); #2301, #2266, #2277 (`page_events.rs:203`, `:257-260`, `:320-327`, `:406`); #2267 (`consent.rs:36-38`, `:153`, `:239-249`); #2302 (`page_events.rs:1197-1207`, `lifecycle.rs:434-448`); #2270 (`driver.rs:1122-1129`, `:1162`, `:1522`, `:1585`, `:1684`, `connection.rs:417`); #2273 (`pool.rs:889-893`, `:1115`, `:472-474`); #2274 (`pages.rs:929-935`, `pool.rs:981-986`, `driver.rs:202-203`, `:218-224`); #2276 (`borrowed.rs:167-173`). #2263, #2268, #2269, #2271, #2272, #2275, #2278, #2279 cite no code.
- **Tickets:**
  - #2263: reorder + update: unblock from #2262; add one read and a timed reading (finding 8).
  - #2264: reorder + update: relay it now; add the post-without-await primitive (finding 7).
  - #2265: update: name all standing readers and the carried state's catch-up (finding 4).
  - #2268, #2273: update: name the Session-keyed tables (finding 9).
  - #2271: merge #1892 into it (finding 8).
  - #2302: update: the cap is a setting (finding 6).
  - #2272, #2275: update: each is two lines for 2,000 to 3,500 lines of source, with no red-first criterion; name their files and one new behaviour each (a navigation's task stops with its Page; the relay's tasks stop with their Session).
  - #2278: update: it removes `Run` workspace-wide but waits for nothing of #2255's contract; fine by transitivity, say so.

### #2139: a crawl's browser pool grows with its concurrency (8 open tickets)

- **Delivers:** Sessions opened on demand, recycling for growth after a warm-up judged on governor samples, a stat record instead of a 403 MB digest per launch, a Spare page that serves the Session's next request, closes off the request's path, a kept hop page under `auto`, and the acceptance run.
- **Verdict: split and reorder.** Part A (#2178, #2179, #2180, with #2177) right after spec #2138; part B (#2181 merged into #2182, #2294, #2183) after the rework (finding 1).
- **Three facts:**
  1. ADR 0143 attributes the gap to contexts (browsers' CPU 268 → 98 CPU-s with one Session) and to recycling (−22 % wall time off). Both remedies live outside what the rework owns: `goodfetch-session-pool` and `pool/rules.rs` with `Pool::judged`.
  2. The spec's own projection is about 45 s against 34 s "after this spec alone". The rest is CDP volume: 57 commands per page, and one browser at 197 s is why two browsers stay the default.
  3. Neither Spider (one context, a page per request closed by a background closer, `spider-rs/spider@v2.53.9 spider/src/features/chrome.rs:2107-2149`) nor Crawlee (`maxOpenPagesPerBrowser = 20`, `retireBrowserAfterPageCount = 100`, `apify/crawlee@v3.18.2 packages/browser-pool/src/browser-pool.ts:368-372`) reuses a page by default. The Spare page is ahead of both if it leaks nothing (finding 12).
- **Ticket statements checked (all true):** #2177 (`pool.rs:576-586`, `:1185`, `:1188`); #2178 (`session-pool/src/pool.rs:288-320`, `:332`); #2179 (`pool.rs:564-619`, `:596-598`, `:622-628`, `:991-997`, `:1012-1013`, `rules.rs:34-41`, `:60-65`, `:78-96`, `:113-133`); #2180 (`browser_cache.rs:390-399`, `:420-424`); #2181 (`tiers.rs:1843-1848`, `sessions.rs:173-201`, `:866-868`, `:1149-1150`, `session_pages.rs:99-101`); #2182 (`page_value.rs:68-96`, `sessions.rs:610`, `:907-915`, `driver.rs:948-988`); #2183 (`matrix.rs:448-460`); #2294 (`pages.rs:929-935`, `sessions.rs:894-930`). The `delivery.rs` lines were not opened: spec #2138 moves them.
- **Tickets:**
  - #2178, #2179, #2180: reorder: before the rework.
  - #2178: update: its criterion "an attempt that panics settles its Session" contradicts its own section "a panicked attempt is #2285's … This ticket builds no mechanism of its own".
  - #2181: merge into #2182: after the rework "closing a Page is stopping its owner", so what is left is five call sites (`attempt.rs:1277`, `:1299`, `race.rs:111`, `:199`, `:400`) that #2182 edits again. Its body still carries "The Session's tracker is built here" beside the section that replaces it.
  - #2182: update (finding 12); move the options record of the `Runtime` question out of the 22 KB body.
  - #2183: update (finding 10).
  - #2139's body (55 KB): move the consumers list of 2026-11-07 and "Tickets of #1838 this spec keeps" out; both are history the tickets now carry.

## spec-access-stealth

**Built and not built** (verified: code):

| Part | State | Citation |
|---|---|---|
| Fetch tiers `http`, `browser_fetch`, `browser`, `light_browser` (one process per attempt), `discovered_api` (learned only; forcing it is refused) | built | `tiers.rs:832-859` |
| Tier choice by sample comparison | built; unused under the built-in default for a handler crawl | `tier_choice.rs:78-86`, `choice.rs:294` |
| Session pool, pools per Label, retirement by score, uses and age | built | `pool.rs:340-380` |
| Proxy tiers | a label only: no code maps a `ProxyTier` to a proxy kind | `pool.rs:363-368`; `rg ProxyTier` finds only `pool.rs`, `store.rs` and the protocol type |
| Proxy providers (`list`, Bright Data, Oxylabs, Apify) | built | `crates/goodfetch-page/src/proxy_provider/` |
| Block causes and detection | 9 rules for 8 vendors | `rules.rs:106-255`, `vendors.toml:11-46` |
| HTTP profiles | one constant, `wreq-util`'s Chrome 149 | `http_profile.rs:20-28` |
| Access modes, Fingerprint methods, Identity profiles, human-like input, version check, Camoufox, Challenge ladder, Challenge solvers, Saved identity binding | not built: no `access_mode`, `fingerprint_method`, `challenge_ladder` or `version_check` in any crate | `pages/blocked.rs:9-10` ("until area 8's Challenge ladder runs first") |
| Goodfetch Chromium | a three-line README | `chromium/README.md` |
| Paid fetch, Web Bot Auth | four setting declarations | `crates/goodfetch-protocol/src/foxhound/settings.rs:148-184` |

### #579 Site access, Foxhound: 36 open, 12 closed
- **Delivers:** the non-browser tiers, their parity with the browser (redirects, cut bodies, decoding), the tier choice, the navigation gate, pools per Label, Bearer tokens, kept responses, Paid fetch.
- **Right?** Yes for everything but Paid fetch: Crawlee's `AdaptivePlaywrightCrawler` and Spider's `smart` mode are the competing answers.
- **True to the code?** Five checks. (1) "`wreq` in HTTP-only `stealth` Sessions": the transport exists, no Session selects it (finding 3). (2) "`fetch.redirect.max` (20, from 1 to 20)": the limit is 19, `crates/goodfetch-protocol/src/foxhound/fetch.rs:264`. (3) "`pay_domains`, `max_price_per_page`": the keys are `paid_fetch.domains` and `paid_fetch.max_price_per_page`, `settings.rs:148,160`. (4) "`fetch.tier` default `auto`": a handler crawl with nothing set is fetched on no tier (finding 1). (5) "3 samples, 500 requests or 24 hours": true, `tier_choice.rs:78-86`.
- **Consistent?** #1640 ("the HTTP tier leaves through the Run's proxy") is a child of #600; it is this spec's transport.
- **Verdict: change.** The three facts: six of its open tickets are built (finding 8); the tier it calls cheapest is not the default path and is incomplete where forced (findings 1, 2); Paid fetch (#779 to #782) serves no comparison a user makes (decision 5).
- **Remaining, by group:** the forced `http` tier's holes (#1640, #1605, a new `User-Agent` ticket, #1730); the sample comparison (#1602, #1636, #1637, #1638, #1639, #1775); browser-fetch and browser parity (#1604, #1622, #1623, #1632, #1676, #1783); gate and lease (#1603, #1627, #1695, #1596, #775); light browser (#1653, #1657); crawl auth and kept responses (#776, #777, #778, #1606, #1615); Paid fetch (#779 to #782).

### #598 and #599 Stealth and Challenge solving, Collie (one spec): 46 open, 4 closed
- **Delivers:** Access modes and the stealth catalog, the Goodfetch Chromium, Identity profiles, human-like input, the version check, block detection, the Challenge ladder and solvers, proxy pools.
- **Right?** The catalog and the ladder, yes: Camoufox, patchright and Spider's `chrome_stealth` are what users compare. The six-platform Chromium rebuilt on every Stable major is a standing commitment larger than any other area's (finding 7).
- **True to the code?** (1) block detection "classifies every page a program's Session loads": true, with no off state, `pages.rs:1124`. (2) "`classify(response, document facts)`": true, `block_detection.rs:111`. (3) "proxy pools by kind and provider adapters": built. (4) "`chromium/` holds the Chromium version, patch series...": it holds a README. (5) "A Challenge goes down the ladder": it raises `blocked`, `pages/blocked.rs:9-10`.
- **Consistent?** #599's story 104 gives the background-page flags to the Goodfetch Chromium; every launch already sends them (`arguments.rs:42-44`). #599's stealth conformance cases and #913 say `Runtime` is enabled "only while a library is attached to a Lent page"; the engine also enables it when a program listens to `console` or `pageerror` (`crates/goodfetch-page/src/page_events.rs:716-729`; ADR 0019's note of #703).
- **Buildable?** #1058 (99 named state pairs, the ladder, two timeouts, the Run trace) is the one oversized ticket; the others are slices.
- **Verdict: split.** The three facts: nothing of the catalog exists; half of it needs no Goodfetch Chromium yet waits behind it through wrong edges (finding 9); the Chromium group waits on #445, whose premises predate the rented server.
- **Remaining, by group:** built with residue (#849, #857, #882); block detection (#871, #878, #1065); catalog without the Chromium (#904, #913, #921, #993, #997, #1012, #1018, #1022, #1028, #1034, #1006); Goodfetch Chromium (#925, #933, #942, #949, #953, #962, #969, #977, #982, #988); Saved identities (#1042, #1047, #1051); ladder and solvers (#1058, #1067, #1071, #1076, #1080, #1086, #1090, #1095, #1122, #1126); proxies (#898); measurement and wording (#1099, #1114, #1118, #1107); Web Bot Auth (#1551).

### #600 Stealth and Challenge solving, Foxhound: 15 open, 4 closed
- **Delivers:** HTTP that presents the browser's network identity, the ladder's crawl steps, escalation by proxy kind, trap links, a managed fetching service through a Fetch backend.
- **True to the code?** (1) `on_block(domain, cause, session) -> Action` with retire-and-replace: the function is `on_block(cause, met)` with two actions, `escalation.rs:45`. (2) "`escalation.proxy_kinds` defaults to the kinds the run's pools configure": the built climb is unconditional, `pool.rs:366`. (3) `profile_for(identity, digest)`: absent. (4) Trap links and `decoy`: built (`crates/foxhound/goodfetch-crawl/src/enqueue/links.rs`). (5) `crawl.trap_links.avoid`: no such setting in code.
- **Verdict: keep, reorder.** Escalation (#1137, #1141, #1145) waits for the pool's rewrite (#2178); the HTTP profile group (#1170, #1175, #1178, #1197) waits for the Chromium; #1205 waits for the Fetch backend kind.

### Stealth as planned: what it commits to, what can be proven, what others ship
- **What the tickets commit the project to** (tracker): a Chromium rebuilt on every Chrome Stable major and security update for six targets (#925), Chromium's suites, WPT and WebGL on a patched and a Control build (#933, #942), fingerprint-chromium's patch series carried forward by Goodfetch itself (#925), signed and attested artifacts fetched by digest (#969), one pull request per Stable version (#953), a weekly and a daily Live check and tracking issues regenerated from LUCI (#962), HTTP profiles captured per digest and platform (#1170), a variations seed with a licence check (#949), and counsel's review before V1 (#1107). A build that falls behind is graded "outdated" by the project's own version check (#1028), so the cadence, once started, cannot slip quietly.
- **What can be proven under ADR 0076** (document): rung 1 whole (consistency between HTTP and browser, CreepJS, BotD, CDP side effects); rung 2 for Turnstile, reCAPTCHA, hCaptcha, Vercel BotID and the proof-of-work challenges, from a datacenter address. Not provable: DataDome, Akamai, HUMAN, Kasada; anything that depends on a residential exit; any solver adapter against its real service (#1086 says so).
- **What competitors ship** (verified in the clones): Spider, a Chrome user agent by default, `wreq` as an optional transport, its `spider_fingerprint` script and `chrome_stealth` (`spider/Cargo.toml:104,140,299`), more than 25 named vendors (`spider/src/page.rs:2284`) and a 2,738-line solver file (`spider/src/features/solvers.rs`); Crawlee, generated fingerprints injected by page script (`packages/browser-pool/package.json:43-44`), browser-like headers over HTTP (`got-scraping`, `packages/http-crawler/package.json:65`) and blocked-page selectors (`packages/browser-crawler/src/internals/browser-crawler.ts:482-501`). Camoufox, patchright and nodriver: not read.
- **Is there a path to a measured lead?** On rung 1 and on the free vendor set, yes, and `standard` already holds the two properties patchright and nodriver are known for (inference; neither was read): no headless token, and `Runtime` off unless a program listens to `console` or `pageerror`. Past that set, no measurement exists to lead on, so no ticket should claim one.

### The order
- **Before any "default crawl" figure:** #1602 (a handler crawl takes a tier at all), #1640, #1605 and the `User-Agent` ticket (the plain-HTTP arm), #1632 (browser-fetch reads a refused body whole), #1636 (resource blocking does not hold under `auto`), #2294 (a page per hop).
- **Before any "success rate" figure:** the same four of the HTTP tier; #857 with its vendors named; #1058's timed wait (today a challenge that would clear ends `blocked`); #913 and #1012 (the methods and headful); #1099's first half; #168; #189 with competitor arms.
- **Waiting behind the refactor for a real reason** (each writes code a refactor spec replaces): #1603 (#2288 gives a page its attempt); #1604 and #1775 (#2167, delivery's attempt and learning); #1640's failure class (#2286); #1602, #1637, #1639 and #768's residue (the tier choice's commits, #2167); #773's residue, #1137, #1141, #1145, #1182, #1186, #1194 (the pool's draw and settle, #2178, and Run state, #2138); #904, #913, #1058, #849's folded read and everything else on a Session or a Page (their owners, #2256).
- **Not waiting for any reason** (pure functions, rule data, the Proving ground): #993 (`generate`), #1028 (`grade` and its table), #857's rules and corpus, #328, #168, #1099's probe pages. They can run beside the refactor.

**Per ticket:**
- `#763, #766, #768, #769, #773, #849, #857, #882: update`: built on `main` since #1583 and never closed; rewrite each as its unmet criteria only.
- `#772: update`: only the transport is built; add #904 as a blocker, and drop #772 from #1137's blockers (escalation needs no `wreq`).
- `#732 (spec #577): update`: drop its criterion "moved from #1137" and its edge to #1137; #1189 already holds the Borrowed-browser Human pause. As written, Collie's Human pause, and through it #1067 and #1001, waits for Foxhound's proxy escalation.
- `#913: update`: its `Runtime` criterion must name the `console` and `pageerror` listeners, and say what a `stealth` Session reports when one is registered.
- `#1012, #1028: reorder`: drop #977 from their blockers; neither needs the Goodfetch Chromium.
- `#1099: split`: probes for `standard`, `none`, `basic` and the stock controls first; the `engine` and Camoufox rows later.
- `#1058: split`: the state table and timed wait; then `challenge_unsolved` details and the trace.
- `#925: split`: Linux x64 first; the other five targets after.
- `#445: update`: its options name the owner's machine only.
- `#1640: update`: move under #579; split the proxy from the light-browser bridge.
- `#1638: update`: needs an owner decision (decision 3).
- `#1071, #1145: update`: their Wall allowance criteria need #757, which neither names.
- `#857: update`: name the vendors (finding 5).
- `create`: the forced `http` tier's `User-Agent`; competitor arms in the Access family; a switch for block detection on a browser page; a comparator and a sampling unit for the tier choice.

## spec-ai

### #601 + #602: one spec in two bodies, 52 open tickets (27 + 25), 0 closed

**Delivers:** the engine side of every AI capability of Collie: the `ai` snapshot with Element references, the three verbs, Plans with Drift and Repair, `expect` and the Verdict, Value transforms, `page.agent`, Model providers with prices and the Model allowance, AI safety, Code mode, search, WebMCP, research, the recorder, Evaluations.

**Verdict: split and reorder.** Keep the design of Plans, `expect`, Grounding, the model driver and the allowance. Re-cut the 52 tickets into runnable specs in a new order (spec-ai-5, spec-ai-6), settle the open decisions first (spec-ai-3, spec-ai-4, spec-ai-7), and correct what is stale.

**The three facts:**
1. Nothing of AI is in `crates/`. The asked search hits only `crates/goodfetch-engine/src/egress/configured_kinds.rs:29` (an egress kind), its test, `crates/goodfetch-test-support/src/ssrf.rs:183` and a Chromium flag. What exists: the report types above, `ModelUsage { calls, tokens }` (`run/report.rs:272`), `PlanReport`/`PlanStatus` (`:355`, `:376`), `UncertainEffect` (`:491`), the governor's `WorkKind::ModelCall` (`crates/goodfetch-protocol/src/governor.rs:31`), the skip reason `model_allowance` (`foxhound/outcomes.rs:82`), the Fake model, and CDP bindings for `Accessibility` and `WebMCP` (`crates/goodfetch-cdp/src/generated/web_mcp.rs`). The **Effect journal has no storage** (spec-ai-1), there is no `script_host`, no Scripted model (#406 open), no MCP server.
2. The spec was written on 2026-10-16 against `28c56ec`, before ADRs 0137, 0142, 0145, 0146 and the refactor campaign. Its statements about "area 3's modules", the Console, `Run`, the page's reads and the provider formats are stale (spec-ai-1, -8, -10, -12).
3. The two bodies are not two specs: 31 dependency edges cross them and neither can be run alone (spec-ai-6).

**True to the code** (checked): "builds on … `run_state` and its Effect journal tables" false (`run_state.rs:92-150`); "`ledger`'s reservations" true (`runs.rs:2399`); "`script_host`" false (no hit); "`code` … from the engine's target renderer" half true: it renders only `page.locator(css)[.nth(i)]` (`crates/goodfetch-page/src/guard/target.rs:12-31`), and a wire `Locator` is `{ page_id, selector }`, "This tracer's locators are CSS selectors" (`crates/goodfetch-protocol/src/page.rs:690-701`); "admission's `model_call` kind" true; "the default mode is area 5's page read" false today (no accessibility read in `crates/goodfetch-page/src`); "`goodfetch-scripted-model` (built by #327)" not built.

**The body.** Each opens with one 2,000-character paragraph naming 66 ADRs, and carries stories, Features bookkeeping and milestone lines. An implementer cannot find in it which actions are Effects (spec-ai-3). Move the story list and the "Stories as Features" notes to the stories file #815 writes.

**Ticket verdicts:**
- #820: update: drop the #232 edge; `CallContext` is already an engine type (`crates/goodfetch-engine/src/composition.rs:61`); it must carry the charging power, not "the Run" (ADR 0145); `ModelUsage` exists in another shape.
- #829: split: the model driver, first adapter and registry (no page) from `observe`; add #1550; drop #232.
- #834: update: add #1550; state the Effect rule; its "kept `check.js` handle" is #1893's, not built.
- #824: update: frames, pointer-cursor marks, the registry edge (spec-ai-12).
- #865: split: `target` (pure functions) from `plan` (format, variants, promotion).
- #870: update: `PlanReport` names the gate that held a promotion.
- #815, #885, #1050: update: the Console is gone (spec-ai-10); #1050 onto #1684's Client.
- #934, #943: merge #1710 into them (spec-ai-8).
- #844: update: one design for locale forms. `crates/foxhound/goodfetch-crawl/src/code_free/fields/printed.rs:1-12` already reads numbers and dates from forms "learned from ICU4X's CLDR data by formatting known values"; the ticket asks both to move it and for `xtask`-generated tables.
- #965: update: #601 says area 3 builds the allowance's ledger side; the ticket says "no published area 3 ticket names the Model allowance". Name the owner.
- #1030: update: the browser does expose an interface, the CDP `WebMCP` domain, used by `stagehand@v3.7.7 packages/core/lib/v3/understudy/page.ts:707-721` and `agent-browser@v0.42.0 cli/src/native/actions.rs:1923-1926`. Keep; all three competitors and Playwright ship it.
- #1085: update: the report lacks ADR 0065:88's "tokens and dollars per verified result".
- #1011, #1003: reorder to last (spec-ai-13). #1035, #1027: reorder to last; #1021: keep the seam, two providers first.
- #1333 (area 11): update: drop its edge to #1246; a snapshot needs no Plan step.
- create: the Fake model's answer forms (spec-ai-2); a model-free comparison (spec-ai-9).

### #603: Foxhound's additions, 9 open tickets, 0 closed

**Delivers:** reading verbs on a fetched document with no browser, acting verbs that escalate, one compile per page layout across a crawl, the crawl's Model allowance, a crawl drafted from a prompt, seeds from search.

**Verdict: keep, reorder last among the AI work, and merge its prompt part into #1969.**

**The three facts:**
1. Its code statements hold: html5ever is the fetch tier's parser (`crates/foxhound/goodfetch-fetch-tier/Cargo.toml:30`), `browser_required` and the tiers exist (`crates/goodfetch-protocol/src/foxhound/fetch.rs:5`, `:29-33`), the Crawlee pin is real (`crawlee@v3.18.2 packages/stagehand-crawler/package.json:70`: `"@browserbasehq/stagehand": "^3.0.0"`).
2. Every ticket stands behind Collie's chain: #1097 has 41 open transitive blockers, #1109 80, #1127 139.
3. `crawl_prompt` and #1127 describe a design a later spec replaced (spec-ai-11).

**Ticket verdicts:** #1127: merge into #1969/#1717. #1097: update: it says "Blocked by #1577" in its body only; say whether the kept tree (merged) is enough. #1119, #1132: reorder to last (Partitioned crawls and `keepable` terms guard no first use). #1093, #1104, #1109, #1115, #1123: keep.

### The area's questions

**Groups (61):** model layer 10 (#820, #934, #938, #943, #947, #951, #965, #1056, #1061, #1073); page view 2 (#824, #829); `act`/`extract`/Grounding/Value transforms 8 (#834, #838, #841, #844, #848, #881, #917, #998); Plans, Drift, Repair 11 (#865, #870, #875, #885, #893, #899, #902, #910, #1003, #1011, #1050); Agent 6 (#957, #971, #976, #979, #986, #990) plus search, WebMCP, research 4 (#1021, #1027, #1030, #1035); Code mode 2 (#1039, #1046); Success checks and Verdict 2 (#853, #858); safety 3 (#923, #929, #1015); Evaluations and test plumbing 4 (#815, #1066, #1078, #1085); Foxhound 9.

**First tried.** A Stagehand user tries `act` and `extract`; a browser-use user the Agent; an agent-browser user the snapshot with refs over the CLI or MCP. Open transitive blockers, engine side: snapshot #824 **5** (#214, #721, #722, #724, #815), `expect` #853 **2**, `observe` #829 **25**, `act` #834 **26**, `extract` #841 **26**, Plan tracer #865 **31**, a named Plan file #870 **67**, Code mode #1039 **55**, `page.agent` #957 **67**, Evaluations #1085 **187**. In an SDK: `act` (#1246) 64, `ariaSnapshot` (#1333) 65, `page.agent` (#1339) 101. Of `act`'s 26, 16 are reached only through one edge: 8 of #2138, 6 of #213, #2213 and #1896 (spec-ai-5).

**The page API and #2256.** 58 of 61 stand on the missing page API: directly #824 (#724 reads), #829 and #853 (#721 locators), #834 (#722 actions), #865 (#721, #726 frames), #1050 (#726); 52 more through them; only #815, #820, #1093 do not. By native edges 20 stand on #2256: #957 through #723 (blocked by #2270) and the 15 behind it (#965, #971, #979, #986, #990, #1015, #1035, #1066, #1078, #1085, #1104, #1115, #1119, #1123, #1127), #838 through #733, #917 through #752, #976 through #732, #998 through #729. By their own criteria six more do, with no edge (spec-ai-12).

**Promotion and the first run:** spec-ai-4. **The field:** spec-ai-5, spec-ai-7. **Proving a lead:** spec-ai-9.

## spec-building

### #1969 A crawl drafted from a prompt (9 open tickets, none built)

- **Delivers:** `run.crawl_from_prompt` returns a `CrawlDeclaration` whose link patterns and locator ladders the engine wrote, checked on pages the model never saw; a draft whose fields all compiled then crawls with no model call.
- **Verdict: keep; merge #1127 into #1717; run #1972 early.**
- **Facts:** (1) `CrawlDeclaration`, `LinkPattern` and `crawl_from_prompt` have 0 hits in `crates/` and `sdks/`, and #1717 has 142 open transitive blockers. (2) The competitor is Firecrawl's open-source prompt-to-crawl, where the model writes the options (`firecrawl@v2.11.0 apps/api/src/controllers/v2/crawl.ts:93-97`); its `/agent` only forwards to a closed service (`.../agent.ts:49-82`). A draft compiled to selectors is a lead. (3) #1972 (a field takes `fallbacks`) has no open blocker and extends code that runs.

### #1978 Evaluations for the building conversation (17 open tickets, none built)

- **Delivers:** in `bench/`, a declared job with three seed pools, stop rules, a selection rule (cheapest model whose Wilson bound clears the bar, zero false successes), a spend guard, and one campaign per job, all on free models.
- **Verdict: change.** Make its frame (#1712, #1980 to #1983, #1993) the frame of every AI Evaluation under #327; keep the five verb jobs (#1984, #1985, #1986); defer the conversation's (#1987 to #1989, #1992) with #2006.
- **Facts:** (1) `bench/` holds a README only. (2) Five of its ten jobs measure framework verbs (`observe`, `act`, `extract`, the injection check, `run.crawl_from_prompt`), not the conversation. (3) It sets up a second seed regime beside ADR 0065's: "This differs from `TESTING.md` and ADR 0065 on seeds".

### #1995 Working copies of Recipes, merged by a CRDT (12 open tickets, none built)

- **Delivers:** eight `working_copy.*` operations on a Daemon, a Loro document per Recipe made of data, a Merge host child process, live co-editing through a relay, save as an installed Recipe version.
- **Verdict: split and defer.** A single-writer Working copy (#1689 without replicas, #2000, #2001, #2002, #2004) is what the conversation needs; the CRDT, the Merge host, co-editing, the relay case, the npm and Python proof and presence (#1997's library part, #1998, #1999, #2003, #2005, #2051) are a multi-user editor's data layer.
- **Facts:** (1) No competitor's source names a CRDT library (0 word-boundary hits for `crdt|yjs|automerge|loro` in Scrapy, Spider, Stagehand core, Firecrawl's API and browser-use). (2) Its tracer waits for three unspecified needs (#1663, #1667, #1685). (3) The only trace in the tree is eight counters for code that does not exist (`crates/goodfetch-counted-work/src/lib.rs:226-244`).

### #2006 A Building conversation and an outside agent (18 open tickets, none built)

- **Delivers:** `conversation.*`, `proposal.*` and `session.join.*`: an engine-side loop that proposes changes to a Working copy a person accepts, and an MCP profile through which a person's own agent joins an attended Session on its turn.
- **Verdict: defer whole, and move its loop mechanics (#2008, #2009, #2010) into spec #601's loop first.**
- **Facts:** (1) #1697 has 117 open transitive blockers, one of them a Console ticket no run will take (finding 1). (2) No provider layer, `page.agent`, journal user, attended Session or MCP server exists (`ModelUsage` is `{calls, tokens}`, `crates/goodfetch-protocol/src/run/report.rs:272-279`). (3) Competitors keep a remembered agent inside the framework (`browser-use@1.0.0 browser_use/agent/service.py:338`, `add_new_task`); none has Proposals on a shared document.

### Tickets with no open spec, by group

| Group | Where it belongs |
|---|---|
| Recipe format: #1663, #1664, #1665, #1666 | **Keep, needs a spec first** (#1663 asks for one). `RecipeManifest` exists (`crates/goodfetch-protocol/src/settings.rs:444-463`) but every start passes `recipe: None` (`crates/goodfetch-engine/src/run.rs:786`, `:952`). |
| Recipe registry: #1667, #1681, #1682, #1687, #1688 | **Defer** behind the format, Schedules and `recipe start` (#1209). Scrapy leaves this to Scrapyd, Crawlee to Apify. |
| Crawl as data: #1805 to #1810, #1812, #1817 | **Keep, early** (finding 4). #1811, #1819, #1820: later. |
| Step list: #1685, #1698 to #1700, #1813 to #1816, #1818, #1686, #1683, #1684 | **Defer; one spec** after Plans (#899, #853, #1050) exist. |
| Plans for a Client: #1799 to #1802; #1803, #1804 | Attach to #601 and #588; #1803 and #1804 with the builder. |
| Models: #1710, #1711, #1715, #1716 | **Keep; attach to #601 and #602.** #1709, #1718, #1900: defer. #1701: with #2006. |
| Any Client's protocol: #1644, #1645, #1651, #1652, #1656, #1662, #1672 | **Keep:** #213 (#1644, #1651, #1652, #1656, #1672), #1943 (#1645), #130 (#1662). |
| Host and relay: #1643, #1654, #1655, #1669 to #1671, #1673, #1674, #1708 | #1943 and #586, **deferred**; #1650 folds into #1756. |
| Tooling and bugs: #1742, #1745, #2043, #2047, #2050, #2088, #2090, #2240, #2249, #2251 | #130 and #325 to #327. #2064, #2128, #2129: #1838. #2100, #2232: fine as filed. |
| Kennel: #2078 to #2080, #2084, #2085 | Outside both Products; open for a reason. |
| #2141 | **Close:** "Not yet specified: _None._" |

### Verdict lines for the tickets that need something

- #1127: merge into #1717: its compile is replaced before it is used (finding 7).
- #1514: split: a contract, its run, three SDKs and two CLI commands in one ticket (finding 4).
- #1972: reorder: first among Features, after spec #2164, whose #2189 changes the tree its readers use.
- #1805 to #1810, #1812, #1817: update: label, re-word against the declaration's tracer, attach to the new spec.
- #1806: update: its "strict today" is false for a crawl's field (finding 13).
- #1689: split: keep the single-writer store and typed edits; its Loro half goes with #1997.
- #1997, #1998, #1999, #2003, #2005, #2051: reorder: after a second editor exists (decision 2).
- #2008, #2009, #2010: reorder: into spec #601's loop (finding 5). #2008 also: update, one pair of cache fields.
- #2011: update: "the plain form" no longer exists once #1717 lands.
- #2012: update: who may accept (finding 6).
- #1712, #1980 to #1983, #1993: reorder: with #327, since they wait for #420, #411 and #413 only.
- #2065: merge into #1689.
- #859, #862, #830, #918, #896, #1202, #1232, #1235: cut (finding 1).
- #1739, #1769, #1747, #1746, #1776: update: re-parent to their specs (#563, #213, #582, #608, #579); #1747 and #1739 are real defects, a charge for a navigation never sent and a `page.request` body no limit bounds.
- #289, #290, #291: update (finding 11).

### Missing

- **Loop efficiency for `page.agent`** (finding 5): no ticket of #601 or #602 holds it.
- **A spec that owns `CrawlDeclaration` as an engine contract:** it exists only as a Client-surfaces ticket (#1514).
- **A ticket that removes the `sample.*` entries** (finding 13): `rg 'sample\.crawl|sample\.echo'` over the dump finds none.

## spec-client-collie-a

### #604 (part 1 of 6): Problem Statement, Solution, stories 1 to 137

- **Delivers:** the reasons and 138 user stories for connecting, closing, errors, time, concurrency, typed data, settings, the page API, Sessions, AI verbs, models, Runs and Effects. No implementation decision. **Tickets:** 1 open (#1705, an `xtask clients check` rule, unlabelled), 0 closed; its stories are built by tickets filed under #606 to #609.
- **Right?** Yes: this is the SDK the goal needs. Playwright has the page API, Stagehand `act`/`observe`/`extract`; none has the honest-result and resumable-Run stories.
- **True to the code (6 checks):** `connect()` finishing `hello` (story 2): true in TypeScript (`collie.ts:58-75`). Scoped close (story 17): true (`collie.ts:100-102`). `engine()` reporting nine facts (story 8): five exist (`client-connection.ts:40-51`). `hello` carrying the language and `log_level` (stories 26, 31): the protocol has both fields (`crates/goodfetch-protocol/src/connection.rs:469-491`), the TypeScript `hello` sends neither (`client-connection.ts:209-215`). Packages in three languages (story 1): `sdks/python/collie/` holds a README only; `crates/goodfetch-collie/src/lib.rs:16-24` exports a composition and no `Collie`. `getByRole` and its family (story 78): the wire `Locator` is a CSS selector only (`crates/goodfetch-protocol/src/page.rs:694-701`).
- **Verdict: keep, change.** Facts: (1) it holds no decision, so an implementer of the Page tracer reads #604, #606 and #607, about 170 KB, to find a few paragraphs; (2) story 138 exists twice (finding 9); (3) it was written at `28c56ec` (2026-10-16), 5,333 commits before the reviewed commit.

### #605 (part 2 of 6): stories 138 to 299

- **Delivers:** stories for lending and borrowing, the testing kit, reading the SDK API, the CLI, the MCP server with Code mode and skills, Framework adapters, Integrations and the HTTP listener, Notifications, `init` and docs, and two Products on one machine. **Tickets:** 14 open, 0 closed: twelve are guides, READMEs and doc checks, plus #1264 (two Products) and #1327 (doc text).
- **Right?** Mixed. The SDK, testing-kit, CLI and MCP stories serve the goal. Stories 249 to 274 (26 stories: six workflow tools, an HTTP listener, eight Notification channel types with six email providers) are a platform's features (finding 7).
- **True to the code:** the CLI stories describe what exists (`executable/catalog_commands.rs`, `exit_codes.rs`, `settings_flags.rs`). `mcp`, `skill install`, `init` and `docs` have no module in `crates/goodfetch-collie/src/executable/` (directory listing): unbuilt, as their open tickets say.
- **Verdict: keep the SDK, testing, CLI, MCP and docs stories; split stories 241 to 274 into their own spec and defer it.** Facts: (1) its 14 tickets are rightly last, each waits for SDK members; (2) 34 stories and 24 tickets (under #608) are adapters, Integrations, listener and Notifications; (3) by the tracker those sit level with the SDK: nothing says the SDK comes first.

### #606 (part 3 of 6): Implementation Decisions I

- **Delivers:** packages and crates, the runtime per language (connecting, transports, lifecycle, logs), errors and outcomes, time and cancellation, concurrency and events, typed data, settings in code, and the catalog mapping (spelling, kinds, generators, manifest, `call`, markers, `Connection`). **Tickets:** 37 open, 1 closed (#1216, the TypeScript tracer).
- **Right?** Yes, and it is the part the project lacks most.
- **True to the code (8 checks):** client/Product split: true. `connection.set_log_level` in the catalog: true (`generated/operations.ts`, entry `connection.set_log_level`). `executable` feature gating the binary: true (`crates/goodfetch-collie/Cargo.toml`, `[[bin]] required-features`). 16 initialisms: true. "Generated: every member a kind expresses": false today; the catalog declares `kind` (`crates/goodfetch-protocol/src/catalog.rs:180-200`, `:309`) and no file of `xtask/src/codegen/` reads it (`rg OperationKind|\.kind`: only `cdp.rs` hits, for CDP types); the layer is one flat class of `locatorClick(params)` methods. "`JSONValue` in TypeScript": the shipped type is `JsonValue` (`sdks/typescript/collie-client/src/key-value-store.ts:10`, exported at `index.ts:19`). "TypeScript on Node 22 uses `close()`": both packages require Node 24 (`sdks/typescript/collie/package.json:27`). "TypeScript presents camelCase": the exported `RunReport` is wire-shaped; `run.ts:39-41` reads `started.run_id`. `goodfetch-runtime` and `goodfetch-collie-client` crates: absent from `crates/`; `xtask/src/codegen/` has `typescript.rs` and `python.rs`, no Rust emitter.
- **Verdict: keep the decisions; change the tickets' cut and order** (findings 1, 2, 5, 6) and refresh the stale lines (finding 8).

### The first program (area question)

Today, verified in code: a TypeScript program can `connect()`, `start()` a Run, use its Key-value store, `finish()` and `close()`. No language has a `Page`, `Session` or `Locator`. Python has generated types and two `Protocol`s (`caller.py:15-28`), no runtime. Rust has neither client crate nor generator.

**By the tracker,** the program that opens a Connection, a Session and a Page, navigates, clicks through a Locator and reads text needs #1296 closed. Its transitive open blockers are 48 tickets. 20 of them have a merge commit on `main` and are still open. 28 are unmerged:

- 11 refactor tickets: #2213 (#2212), #1896 (#1838), and #2166, #2243, #2286, #2285, #2244, #2246, #2245, #2167, #2168 (#2138);
- 2 engine tickets: #721 (locator constructors), #1544 (Run start under ADR 0102);
- 3 Python test helpers: #394, #399, #401;
- 12 SDK tickets, in this order: #1221 → #1223 and #1218 → #1231 → #1233; #1225, #1227 → #1230; #1234; then #1236 → #1237 → #1296.

Each SDK ticket is delivered in three languages at once, so no language arrives before the others. The refactor reaches the chain by two edges, neither of which a Collie page needs (finding 1).

**By the code,** the distances are: TypeScript, one new ticket (finding 2); Rust, #1221 then #1223 then a Page slice; Python, #394, #399, #401, #1218, then a Page slice. None of these touches a file the refactor campaign rewrites.

### The Rust SDK (area question)

The specs give a Rust program **a linked engine reached through the same Client and JSON**, not typed in-process calls: `goodfetch-collie-client` is the JSON-RPC runtime ("transports, `hello`, framing, request correlation, flow-control credits", #606), `goodfetch-collie` adds `Collie` and "the linked Collie engine, composed as the executable is"; handles are `Arc` clones, calls are `Call<T>` builders, each result keeps `raw()` JSON, and the engine runs on a second Tokio runtime built by `goodfetch-runtime` (ADR 0081, lines 34 and 111, rejects running it on the program's). #1221's first criterion is "A Connection over the in-memory network completes `hello`, one call and `close()`". The engine's in-memory network is a byte pipe: `tokio::io::duplex` of 64 KiB (`crates/goodfetch-engine/src/transport.rs:52`, `:546`). Tickets exist: #1221 (client crate; its one open blocker, #214, is merged) and #1223 (tracer; blocked by #882, #222, #1221). The Rust part of every later concern is inside the three-language tickets; no ticket names the Rust generator. Finding 4 gives what this costs.

## spec-client-collie-b

### #607 (part 4 of 6): the SDKs' side of the page, Sessions, AI verbs, the Agent, Models, the Run, the testing kit, borrowing and lending, SDK handlers

- **Delivers:** how TypeScript, Python and Rust spell everything a program holds: `Page`, `Locator`, routes, waits, files, `run.newSession`, secrets, `act`/`observe`/`extract`, `page.agent`, usage, `collie.start`, Effects, the Key-value store, `TestEngine`, recordings, `borrow`/`lend`, one `connect()` option per Plugin kind.
- **Tickets:** 54 open (12 marked M2, 25 M3, 17 M4), 0 closed.
- **Verdict: keep the content, change the tickets and their order.**
- **Three facts:**
  1. It is only the client half of the Playwright surface. The engine half is #576 (#721, #722, #724, #726) and #577 (#723, #725, #727, #729). Today the engine acts with `Click`, `Fill`, `Press` only (`crates/goodfetch-page/src/guard.rs:65-72`) on `{ page_id, selector }`: "This tracer's locators are CSS selectors" (`crates/goodfetch-protocol/src/page.rs:689-700`). The catalog holds no element read, no `aria_snapshot`, no `screenshot`, no `select_option` (`rg` over `crates/goodfetch-protocol/src`).
  2. Every ticket asks for "all three SDKs", so its first ticket (#1230) waits for the Rust and Python tracers (#1223, #1218, open), although a TypeScript `Run` exists (`sdks/typescript/collie-client/src/run.ts:27`).
  3. Two edges are missing and two values are wrong (findings 2 and 6).
- **Per ticket:**
  - #1237: split: locators (after #721) and actions with strictness (after #722).
  - #1296: update: add #724 as a blocker.
  - #1333: reorder: drop blocker #1246.
  - #1230: update: `startedAs` is `new`, `existing`, `resumed`.
  - #1303: update: `maxRedirects` is 0 to 19, default 19.
  - #1297: update: state the two `page_events_lost` rules (finding 10).
  - #1304, #1291: update: Shared-path clauses (finding 10).
  - #1311: update: the Console.
  - #1331: cut (defer): the Python sync `borrow` relay.
  - #1301: update: `mhtml` only if a user asks.

### #608 (part 5 of 6): CLI, MCP server and Code mode, skills, Framework adapters, Integrations and the HTTP listener, Notifications, `init`, docs

- **Delivers:** every surface generated or written beside the SDKs.
- **Tickets:** 52 open (4 M1, 11 M2, 1 M3, 36 M4), 5 closed (the CLI tracers, among them #1174, #1180, #1183, #1191).
- **Verdict: split.** CLI, MCP, skills and the `webhook` channel stay and move early; Integrations, the HTTP listener, the other Notification channels, two of three adapters, remote-MCP OAuth and the two oldest MCP revisions are deferred (finding 7).
- **Three facts:**
  1. No MCP code exists beyond the enum value (`crates/goodfetch-protocol/src/connection.rs:49`), and the piece that makes an MCP server compete, the snapshot with element references, sits in M4 behind the AI verbs and the Agent (finding 1).
  2. Its "Crates and modules" section is false since 2026-11-07: `goodfetch-cli` was merged into `goodfetch_collie::executable` (commit `b8a5daa65`).
  3. It names the Console 18 times and never ADR 0137.
- **Per ticket:**
  - #1364: split in three (finding 1).
  - #1372: reorder: drop blocker #1237.
  - #1359: update: the Console link in a Human pause; crate or module (decision 3).
  - #1188, #1199, #1203, #1206: update to the remaining delta (finding 11).
  - #1207, #1210, #1212, #1213, #1394, #1427: update: the Console.
  - #1400, #1401, #1403, #1405, #1406, #1408, #1409, #1411, #1387, #1388, #1389, #1398, #1380, #1381, #1382, #1367, #1425: defer (finding 7).
  - #1369: update: the two newest revisions.
  - create: the engine ticket for `page.aria_snapshot` (finding 1); the agent command group (decision 2).

### #609 (part 6 of 6): Testing Decisions, Out of Scope, Journeys

- **Delivers:** where each surface is tested, the conformance case list, the counted figures, ten new Journeys.
- **Tickets:** 13 open (1 M2, 4 M3, 8 M4), 0 closed; all thin Journey or guide tickets.
- **Verdict: keep; update #1452 and the milestone text; defer #1458, #1459, #1460 with their surfaces.**
- **Three facts:**
  1. #1452 asserts "the Run is visible in the Console" with "a step pinned to `console`", which ADR 0137 makes impossible, and waits for #1367 (OAuth) before its stdio variant can be proved.
  2. `specs/609.md:146` orders the area by milestone ("the CLI generated from the catalog is M1, the SDKs, MCP and skills M2 …"); ADR 0136 makes milestones ticket metadata.
  3. Its seams and suites need no change.

### The four questions of the assignment

**1. Where the Playwright page API is, and what builds each missing capability** (E: engine ticket, S: SDK ticket; edges from `index.tsv`):

| Capability | E | S | Notes |
|---|---|---|---|
| `Page`, `goto`, `Response` | built | #1236 | S waits for #1230, #1233, #1234, so for #1223 and #1218 |
| `getByRole`, text, label, XPath, `filter`, `nth` | #721, no open blocker | #1237 | |
| Actions beyond click, fill, press; `force` | #722 ← #721 | #1237 | **no edge S → #722** |
| Reads (`textContent`, `isVisible`, `count`) | #724 ← #722 | #1296 | **no edge S → #724** |
| `evaluate`, init scripts | #704 (operations exist) | #1296 | |
| Frames, closed shadow roots | #726 ← #721 | #1307 | |
| Gesture order, `keyboard`, `mouse` | #723 ← #2270 | none | the only edge to the rework |
| Waits | built (#705 closed) | #1299, #1300 | |
| Routes, dialogs, locator handlers | #702, #725 | #1297 | `route.*`, `dialog.*` exist |
| Uploads, downloads | #727 ← #790, #1234, #722 | #1301 | |
| Screenshots, PDF | #729 ← #727, #728, #723 | #1301, through #804 | |
| Raw CDP | #751 ← #723, #720 | #1304 | |
| Accessibility snapshot | `ai` mode: #824; default mode: **no ticket** | #1333 | finding 1 |
| Tracing | #1026, spike #1055 (spec #1937) | #1284 (`RunTrace.saveAs`) | no viewer in a Product (finding 8) |

**2. MCP and CLI.** MCP: #1359 (tracer) → #1360 (projection) → #1363 (profiles) → #1365 (HTTP) → #1367 (OAuth), #1369 (revisions); #1371 (docs, skills), #1364 (AI and site tools), #1372 (diffs), #1373 (`page_agent`), #1375 (Code mode); test tickets #414, #416, #419; Journeys #1452, #1454. CLI: the closed tracers, then #1188, #1199, #1203, #1206, #1207, #1209, #1210, #1212, #1213, #1214, #1250, #1251, #1361 (`skill install`), #1422 to #1427 (`init`). The MCP server is not placed where the goal needs it: finding 1.

**3. Stale against the page crate's rework.** No ticket of the three specs names a file of `goodfetch-page`: `rg 'crates/|\.rs\b'` over the 119 tickets finds only #1400 and #1401, on `goodfetch-engine`'s `rpc`. What is stale is indirect: the engine tickets they wait for (finding 3), two Shared-path clauses on rows ADR 0146 amends, and the two `page_events_lost` rules no SDK ticket states (finding 10).

**4. Keep, defer, cut:** finding 7.

## spec-client-foxhound

### #610 (part 1 of 2: Problem, Solution, 154 user stories) — 8 open tickets
- **Delivers:** the stories; its tickets are the Journeys (#1507 to #1511, #1517), the docs rules (#1521) and the coding-agent check (#1530).
- **Verdict: change.** Keep as the story list; defer the stories of the surfaces finding 7 defers; add the stories findings 1, 2 and 4 need.
- **Facts:** (1) stories 1133 to 1146 are agent, workflow-tool and warehouse surfaces no crawl framework ships in its core; (2) no story says how fast a program-handled crawl must be; (3) stories 1026, 1027 and 1032 fix "no selector API beside the page", the costly choice of finding 1.

### #611 (part 2 of 2: Implementation and Testing Decisions) — 64 open tickets
- **Delivers:** the three Foxhound SDK packages, the `Crawl` value, `CrawlContext`, Hooks and SDK handlers in code, `startCrawl` and `CrawlRun`, the testing kit, the CLI and MCP additions, adapters, loaders, Integrations, an Airbyte source, Notifications, `init`, docs.
- **Verdict: split and reorder.** (a) "The crawl in code": #1464 to #1483, #1486 to #1489, #1492 to #1496, #1499 to #1506, #1513, #1516, #1531 and #610's Journeys. (b) "Surfaces around the crawl": the rest, deferred. Inside (a), Rust is a sibling of TypeScript and built first (finding 3), and the read path and its measurement are added (findings 1, 2, 4).
- **Facts:** (1) a handler's read is one JSON-RPC call and one pool hand-off, with no batched read and no in-process form for Rust; (2) 53 open tickets stand before the TypeScript tracer and 58 before the Rust one, 11 of them refactor tickets; (3) nothing measures a program-handled crawl.
- **True to the code** (seven statements checked): Label `page` and Dataset `pages` as the code-free shorthand, true (`crawl.rs:201-231`); `crawl.handler.concurrency` 16 and `crawl.retry.max` 2, true (`crawl.rs:709-758`); the skip reasons, true (`foxhound/outcomes.rs:63`); `NotAddedReason`, stale: the code adds `trap_path`, `trap_link`, `link_limit` (`foxhound/frontier.rs:229`); "one thin crate over `goodfetch-collie-client`", false (finding 9); `crawl.content_types` checks a handler's `goto`, false (finding 8); a dead worker's attempts end `handler_lost`, false: the catalog ends them `client_gone` (`crawl.rs:598-605`, used at `goodfetch-crawl/src/delivery.rs:1854`), a code #611's error table lacks, with `lease_lost` and `staging_full`.

### Answers for this area

- **First program, in order.** TypeScript: #1464 (packages connect) → #1467 (tracer: `Crawl`, `label`, `handle`, `dataset`, `startCrawl`, `enqueue`, `push`, `finish`, `records()` read). Python: then #1468. Rust: then #1469. To read the page: #1470 → #1471 → #1473 (`content()`, `response.text()`) → #1474 (Locators). Then #1486 (typed `push`), #1487 (`records` live), #1492 (report).
- **Distance.** Open tickets before each, by closure: 53 before #1467, 57 before #1468, 58 before #1469, 73 before #1473. #1467's 53: spec #213 13, #606 11, #2138 9, #326 5, #577 3, #581 3, #611 2, #607 2, #599 2, #580, #2212, #1838 1 each.
- **Blocked by the campaign:** all of them, through `#1467 → #217 → #2167` and `#1467 → #1230 → #1544 → #2168`: #2166, #2167, #2168, #2243 to #2246, #2285, #2286 (spec #2138), #2213 (#2212), #1896 (#1838). #1473 adds #2136, #2184, #2187, #2188, #2189 (#2164). Only #1513, #1706, #1713 and #1714 have no open blocker.
- **Code #2138 replaces.** No ticket names a file; by behaviour: #1467 (one delivery per attempt, commit once), #1471 (an enqueue's answer waits on a writer commit today, `enqueue.rs:77-79`; from memory after), #1477 (`lease_lost`), #1486 (a push's own transaction, `push.rs:63-66`), #1493 (resume and `handler_lost`), #1494, #1495 and #1510 (`run.seeds`, `run.failed_requests`, `run.outcomes`, which #2138 says may lag a write by one batch), #1496 (progress from memory), #1497 (fencing with Leases in memory), #1513 (`--follow`, the `SIGINT` Checkpoint).
- **What crosses the Connection per page:** one `crawl_request.handle` request and its answer; one call per page read; one call per `push`; one per `enqueue`; one or two per `enqueueLinks` (two with a Payload function: `crawl_request.links` then `.enqueue_links`, `enqueue/links.rs:1-9`); one round trip per Hook in code per stage (ADR 0104). **Batched:** the links of one `enqueueLinks`, `run.add_seeds` and event delivery. Handler requests, reads and pushes are not. A page with fifty reads, one Record and one `enqueueLinks` is 53 or 54 request and answer pairs against none for a code-free page.
- **Ceiling.** None is designed. The bound is `crawl.handler.concurrency` (16 on each Connection, `crawl.rs:530`, `:749-758`) over the handler's own latency, which the round trips set. Measured today: code-free raw, 995 pages a second against Spider's 11,766 (spec #2138); a handled page costs one writer commit more than a code-free one before any push or enqueue (3.385 against 2.385, `TESTING.md:1516`). No ticket measures a handled crawl (finding 4).

## spec-collection

### #580 Collection, Collie: 24 open, 9 closed
Delivers `page.formats`, Downloads kept with their Run, `scrollCollect`, the Key-value store, the Response cache, Response recordings and the WARC reader and writer. **Verdict: split.**
- The formats, the Key-value store and Downloads are built; #790 and #791 have merge commits (`f6e0e72f2`, `e16eb099b`) and stay open for deep-review lines.
- 16 of its 24 tickets are the Response cache and recordings, of which nothing exists. That is a spec of its own, and with #1031, #1037, #1072 and #1024 it is the whole WARC and replay capability. Scrapy (`HTTPCACHE`) and Spider (`cache` features, spider@v2.53.9 `spider/Cargo.toml:278-280`) have a cache; none replays a whole Run from WARC.
- The body (54 KB) was written at `28c56ec2` and calls `goodfetch-extractor` "new"; an implementer cannot tell from it what exists.

### #581 and #582 Collection, Foxhound: 20 + 47 open, 30 + 6 closed
One spec in two issues (79 KB): the Frontier, Politeness for a crawl, the Session pool, tiers per Label, Datasets, Exports, about 56 Sink types, change tracking, WARC output, code-free crawls. **Verdict: split and update.**
- 13 open tickets are built and merged (finding 6); the spec's "crates to create" all exist except `goodfetch-sink`.
- 30 of the 47 tickets of #582 are Sinks. Sinks become their own spec, cut to a first build (finding 7).
- Its Implementation Decisions describe a file-first Frontier that #2138 replaces, and interfaces the code never had (finding 10).

### #1836 Continuous crawl: 21 open, 0 closed
A Run that does not end, revisits each URL by a Revisit policy, and reads feeds and sitemaps as standing sources. Competitors: StormCrawler and Nutch (Java); no Rust crawler, Scrapy or Crawlee has it; Spider has only a `cron` feature (`spider/Cargo.toml:311`). **Verdict: keep, reduce to a first build of 13 tickets** (finding 9).
- Its statements about today's code hold: `Seed` is untagged (`goodfetch-protocol/src/foxhound/crawl.rs:35-41`), the sitemap parser returns only URLs (`sitemap.rs:121-127`), `crawl.keep_alive` exists (`crawl.rs:760-762`), the Daemon holds its idle stop for a live Run (`goodfetch-engine/src/daemon.rs:191`).
- Its storage text is file-first; the tickets' bodies say per-outcome commits while their comments say batches.
- Two tickets are useful to every crawl and need nothing of the rest: the feed seed (#1851) and `<lastmod>` and `news:` in sitemaps (first half of #1852).

## spec-engine-runtime

### #213 Engine runtime (V1 area 3)

**What it delivers.** One engine library run as an Attached engine, a Daemon, an Exposed Daemon or a Group member: the protocol server, Run state with Checkpoints and resume, run epochs and Leases, admission, the Resource governor, the Usage ledger, shared Politeness, settings, the Script sandbox's host, Daemon groups and Partitioned crawls. 146 stories.

**Right?** The core is what the goal needs, and each part has a named competitor pain behind it (spec lines 11-17). Daemon groups with a Lead Daemon, group backups, `TokenReview` joins and Partitioned crawls (stories 106 to 120, 145) are a platform: no crawler or browser-automation library a user compares Goodfetch with ships them (Crawlee, Scrapy, Spider and Playwright have none: a text search of the three crawlers' clones for "partition" and "rendezvous" finds no such feature, an `inference` from that search; Scrapy users add scrapy-redis). They are worth having; they are not what makes the framework lead, and nobody can reach them before a `Crawl` object exists.

**Tickets.** 20 closed; 49 open sub-issues: 48 tickets and the spec #1577, filed as a sub-issue of #213.

| Group | Tickets | State |
|---|---|---|
| Runtime core, built, open for a remainder | #214, #217, #218, #220, #222, #225, #226, #227, #231, #232, #234, #235, #238, #239, #256, #259, #1541, #1547, #1548, #1566 | 20, code on `main` |
| Runtime core, not built | #1544 (start table), #1546 (Hooks dispatch), #1550 (Effect journal), #254 (raw CDP attach Leases) | 4 |
| Platform | Daemon groups #242 to #247, #258, #1617; Partitioned crawl #248, #249; Politeness store #240, #241; object-storage Checkpoints #229; thresholds #233; ops listener #230 (built) | 14 to build, 1 built |
| Script sandbox | #250 to #253 | not built; blocked by #210 and area 7 |
| Hardening, measurement, chores | #237, #1586, #1762, #1782, #2115 | not built |

"Built" is `tracker`: pull request #1583 lists each as "Part of #n", and `git log` holds a "chore: merge #n" commit for each of the 21.

**True to the code?** Nine statements checked.

1. Line 9, "today that engine does not exist. No process speaks the protocol": false; `crates/goodfetch-engine/src/` is 109,777 lines.
2. Line 263, `synchronous=FULL` by default: true today (`run_state.rs:237-238`, `#[default] Full`); spec #2138 makes `batch` the default (#2168).
3. Line 273, work-item Leases move under `crates/foxhound/`: done (`goodfetch-crawl/src/lease.rs`); #217 still asks to "name" the crate.
4. Line 285, the gate in admission is an interface: true (`admission.rs:1-8`).
5. Line 315, the per-domain part "and robots.txt" moves under `crates/foxhound/`: false; `crates/goodfetch-engine/src/robots_txt.rs` (855 lines) and `retry_after.rs` are in the engine, and only Foxhound's crates call them.
6. Line 316, a Permit per request in one transaction on the Politeness file: true today (`politeness.rs:1-9`); #2171 and #2172 replace it by default.
7. Line 308, slice sizing: true (`ledger/sizing.rs:29-32`).
8. Line 245, positions and a kept window: true, 4,096 events (`rpc/event_stream.rs:173`).
9. Line 295, the allowance "re-read every sample": true, and it re-reads both settings files too (`governor.rs:329`, `:467`; `settings.rs:166-169`), which #234's design section asks to stop.

**Consistent?** No: with ADR 0142 (lines 263, 287, 316), with ADR 0143 (line 296, "recycle after 100 pages"; #235's amendment makes `recycle_pages` unset), with ADR 0040's note (line 297, round-robin over domains; now `fewest_in_flight`), and with spec #1749, "take the Console out of both Products and the engine" (stories 9, 19, 75, 76 and line 255 give the Daemon a Console).

**Ordered right?** `rollout-order.md` runs it among "Features" as one `/implement-spec` run of "every open ticket of that spec, whatever its milestone". That one run would hold `TokenReview` joins and the three tickets the SDK waits for.

**Verdict: split.** (1) Close the 21 built tickets on what they built; file their remainders where they can be done (finding 1). (2) Keep #1544, #1546, #1550, #254 and the hardening tickets as #213's live scope, with the new tickets of findings 4 to 9. (3) Move #229, #233, #240 to #249, #258 and #1617 to a spec of their own, after the SDK surface and the Sinks. (4) Move #250 to #253 beside areas 7 and 9, the Script sandbox's only callers.

**Per ticket.**

- #214, #218, #220, #222, #225, #226, #227, #230, #231, #232, #234, #235, #238, #239, #256, #259, #1541, #1547, #1548, #1566: update: close on what merged; one new ticket per remainder.
- #217: update: the body's "this ticket names it" is done; the rest is #2167's (its own comment of 2026-11-07).
- #225: update: delete "Shared paths design change"; it is built (finding 3).
- #234: update: the design section stands; its lines moved (`governor.rs:329`, `:467`).
- #239, #1541, #240, #241: update after #2172: bodies describe a transaction per Permit; add edges from #2172 and #2173 (finding 2).
- #243: update: the title still says "group-wide Limits and an unreachable lead", which its body gives to #258.
- #1617: merge into #243: #243's second criterion builds the same *group member* scope.
- #1544: split: start table and codes; input comparison and fixed keys; `detached`. Add an edge from #2258.
- #1546: split: order, deadline and retries; a failed Record-stage commit; the `registered` origin. Add a direct edge from #2167.
- #1550: keep; its three blockers (#218, #231, #232) are built.
- #2290: update: add finding 6's interleaving as a test.
- create: six tickets, findings 4, 5, 7, 8, 9 and 10.
- #1577: reorder: a spec is filed as a sub-issue of #213; detach it.

**Missing.** Beyond findings 4 to 10: nothing a leading Product needs in the core is without a ticket. The gap is in the other direction: what is built is not recorded as built.

## spec-person-client

### #1937 A person acts through a Client (50 open, 0 closed)

Delivers five things under one title: answers to "Needs you" in the CLI (13 tickets), the Live view with its lock, grants, web component and WebRTC (11), the Run trace's Timeline and failure groups (10), accounts, roles, passkeys, OIDC, named tokens and step-up (11), and Foxhound's data reads (5).

**Verdict: split in four, keep 27, defer 12, cut 11.**

1. The answers are what automation needs, and they sit behind the Live view in the tracker (finding 2).
2. Accounts and WebRTC are a team's operations product. No competitor's open-source framework has them, and they link a WebRTC stack and libvpx into both executables (findings 1, 7).
3. The spec is true to the code where it describes dispatch, the listener and the Audit log's person, and stale where it says the Console is gone (finding 8).

- **Keep, as "A person answers in the CLI":** #1938 (trimmed), #1939, #1940, #967 (its CLI half), #1064, #1068, #1096 (its CLI half), #1112, #1120, #1094, #1101, #1075, #1079, #1143 (rewritten without roles or step-up).
- **Keep, as "The Run trace and its Timeline":** #1026, #1032, #1038, #1044, #1048, #1059, #1110, #1238.
- **Keep, moved to their domain specs:** #1217, #1220, #1240, #1247, #1249.
- **Defer, as "Live view, JPEG tier":** #959, #974, #978, #987, #995, #1009, #1014, #1020, #1055, #1105; and #1151, #1252 (named tokens, made by the OS user, without accounts).
- **Cut from the framework:** #999, #1004, #1177, #1941, #1125, #1942, #1131, #1135, #1138, #1147, #1185.

Ticket lines:
- `#967: split`: `human_pause.answer`, the `human_pause` kind and the CLI prompt need #732 and #1940 only; the channel's half waits for #959.
- `#1064: update`: drop the edge to #1032; one criterion ("the Timeline shows") moves to #1032.
- `#1096: split`: as #967.
- `#1026: update`: drop the edge to #959; the trace owns its frame source and the Live view reuses it. Its code citations have drifted (finding 9).
- `#1939: update`: say what `kennel` gets (finding 3).
- `#959: update`: the frame source cannot be "in `goodfetch-engine`" (finding 9); `live_view.enabled` off by default (finding 5).
- `#974: update`: add a criterion that the holder's pointer and key input reach the page in order (finding 13).
- `#978: update`: add edges to #1020 and #987, which its Journey and its login use.
- `#1009: split`: keep a waiting pause's browser time under the Limits; drop the `live_view` Usage kind.
- `#1075, #1079, #1143, #1249: update`: each carries an "on a Daemon with accounts … step-up" clause and #1143 and #1249 an edge to #1138; both go with the accounts.
- `#1394, #1050` (other specs): update; #1394 still builds its link from `notifications.console_url` (`tickets/608/1394.md:11`), against #967's "names the command that answers it", and #1050's title is "a Console recording becomes a Plan".

### #1943 A Client relay, allowed origins and a Call key (18 open, 0 closed)

Delivers an outbound link from a Daemon to a relay the person runs, pairing by a typed code (SPAKE2, then Noise), Connections sealed end to end, a per-call signature bound to a passkey check, an allowed-origin WebSocket for a page elsewhere, a TypeScript package for all of it, and Live view signalling through the relay.

**Verdict: cut 15, defer 3 (#1647, #1945, #1948).**

1. It builds for an interface that exists nowhere: the spec puts "any interface" and "a browser build of the SDKs" out of scope, so its only Clients are test Clients and a sample.
2. No competitor ships this in its open-source framework; the nearest is a cloud's live URL (finding 1).
3. Its security claim is sound against the relay and silent about the interface's host, which is the party that can read and act (finding 6).

### #1957 Attended Sessions (12 open, 0 closed)

Delivers a Session a person may take at any time: Automation calls fail or wait while a person holds control, a take stops a running Gesture at a Safe point, control passes between people, the Run outlives its Connection, and a restart brings back login and tabs.

**Verdict: defer whole, until a Live view exists and a Client shows it; move #1965's state capture out now.**

1. The person's input arrives only through the Live view channel: the spec puts a CLI command out of scope and cannot see input in a headful window. Without #959, #974 and a viewer it has no user.
2. Its "gate and stop" paragraph is written against `PageLife` and `sessions`, which spec #2256 replaces with a Page's owner that holds the Gesture order (finding 9).
3. #1965 builds what #1615 and #920 build for a crawl's pool Sessions, and a plain Collie Session of a resumed Run gets neither (finding 10).

Ticket line: `#1965: merge` into one Sessions ticket with #1615's capture (finding 10).

### What these specs build, grouped

| Group | State at `456479cff` | Tickets |
|---|---|---|
| "Needs you" and Reconciliation | **Partly.** The list, six kinds, dismiss and three answers exist (`crates/goodfetch-protocol/src/needs_you.rs:386-443`). `run.reconcile`, `human_pause.answer` and any confirmation are absent from the 110 catalog operations. The CLI offers `needs-you list` and `dismiss` only. | 13 |
| Human pause and taking control | **Partly, unreachable.** Table rows (`sessions/lifecycle.rs:606-615`) under a dead-code `expect` (`:451-458`); the progress type (`crates/goodfetch-protocol/src/run/progress.rs:107`); `Run::human_pause` (`crates/goodfetch-engine/src/runs.rs:1419`), whose one caller is a test (`engine/tests/pauses.rs:44`, LSP). No `page.pause`, no lock. | #732, #967, #974, #978, and #1957's 12 |
| Live view | **Not built.** Only `live_view.hiding` and five register rows for a frame nobody sends (`TESTING.md:1464-1468`). | 11, and #1646, #1954, #1955 |
| Timeline | **Partly.** The Run trace is the request log and the Provenance log (`crates/goodfetch-engine/src/run_trace.rs:1-20`): no frame, no snapshot, no `run.timeline`. | 10 |
| Accounts, roles, passkeys, step-up | **Not built.** What exists is the Console's sign-in driver with one principal, `OsUser` (`crates/goodfetch-engine/src/people.rs:63-66`), which #1752 removes. | 11, and #1642, #1675, #1949 |
| Client relay, signalling, TURN | **Not built.** `Cargo.lock` has no `snow`, `spake2`, `str0m`, WebAuthn, CTAP, OIDC or libvpx crate; `Surface` has no `third_party`. | 18 |

### What a framework needs, and what competitors ship

- **Needed because automation needs it:** a Human pause (the login recovery and the Challenge ladder end in one; `consent.on_wall: ask` answers `capability_unavailable` until it exists, `crates/goodfetch-protocol/src/settings.rs:570`); a person's answer to an uncertain Effect and to a confirmation (ADR 0029 makes "it did not happen" the only way to redo an Effect); the Timeline, which is how a developer debugs.
- **An operations product for teams:** accounts, roles, passkeys, OIDC, a Lead Daemon's Accounts store, the Client relay, pairing, TURN, phone input, WebRTC video, Attended Sessions for several people.
- **Competitors, in the open-source framework:**
  - Playwright has `page.pause()`, which zeroes the timeouts and opens its Inspector on a headed browser (`microsoft/playwright@v1.65.0 packages/playwright-core/src/client/page.ts:906`); no answer, no list, no remote view.
  - agent-browser, in Rust, has a local `stream` of CDP JPEG frames with `input_mouse`, `input_keyboard` and `input_touch` and an `Origin` check (`vercel-labs/agent-browser@v0.42.0 cli/src/native/stream/websocket.rs:308, 623-644`); no WebRTC, no account.
  - Stagehand's and browser-use's live views are their clouds' URLs (`browserbase/stagehand@stagehand-server-v3/v3.7.7 packages/core/lib/v3/v3.ts:1204`; `browser-use/browser-use@1.0.0 browser_use/browser/browser.py:649, 951`, "anyone with the link can drive the browser").
  - None has accounts, passkeys, OIDC or a sealed relay.
- **The smallest Human pause** that the AI verbs and login flows need: `page.pause({ reason, until, timeout })` returning `HumanPauseResult`; the page's existing `Paused` rows; `timeout.human_pause` and `session.recovery.human_pause`; the pause listed in `run.progress().pauses` and as a `human_pause` kind of "Needs you"; `human_pause.answer(pause, done | decline, note?)` given in `needs-you answer`, "Done" accepted only while `until` holds; `call_cancelled` with `by: "browser"` when the window closes. The person acts in the headful window. That is #732, the CLI half of #967, #1939 and #1940: no channel, no lock, no account. On a browser nobody can see, the pause refuses at once (finding 4's last line). It already exceeds every competitor above.

### With no Console, which Client?

- The tickets were rewritten off the Console: `rg -i console` over the 80 tickets finds five files, each about the browser's console messages or saying that the Console or its key is gone. They are not written against the removed surface.
- They are written for surfaces that do not exist: #1937's one viewer is `<goodfetch-live-view>` on a page the developer writes and serves ("no viewer page from the CLI"), so a person with only the Products installed cannot watch a Live view; #1943's interface is nobody's; #1957's operations reach SDKs only.
- The one person-facing Client that exists besides the CLI, the Kennel, appears in none of the three specs or their tickets (`rg -i kennel`: no hit), and #1939 would lock it out (finding 3).

## spec-plugins

### #595 + #596: Plugin protocol, Collie (one spec in two issues)

- **Delivers:** a plugin protocol (newline-delimited JSON-RPC over stdio) for eleven Plugin kinds in four forms (built-in, process Plugin, SDK handler, Script Hook); confinement of process Plugins on three OSes; an OCI Plugin store, a Sigstore-signed Plugin index, a lockfile, approvals; settings-named Hooks on a Collie Run; routing of SDK handlers. #595: 0 tickets. #596: 56 open, 0 closed.
- **Verdict: split in three and reorder.** (a) *A program's own Plugins*: kind contracts, the registry, SDK handlers (#823 first half, #1029, #1043, #1054, #1057 and each kind ticket's handler half), run with the SDK specs. (b) *First-party process Plugins*: #810, #813, #816, #819, #827, #831, #837, #855, run when the Script sandbox (#250) or a sink process (#1176) first needs them, #813 and #816 first, and #855's edges to #833 and #842 looked at again. (c) *Third-party Plugins*: the other 34 tickets, deferred (list in spec-plugins-4).
- **Facts that drive it:**
  1. A program's own code waits behind the platform: #1346 (one option per kind on `connect()`) has #810, #813, #819, #823 and #1029 among its open blockers, so SDK handlers wait for Linux seccomp and Landlock.
  2. No framework in the field has parts (c): Scrapy, Crawlee and Spider extend by code in the program's process (`spider@v2.53.9 spider/src/website.rs:1385-1387`; `crawlee@v3.18.2 packages/browser-crawler/src/internals/browser-crawler.ts:224,243`), and Playwright has none beyond its API (the assignment's statement, not re-read in Playwright's source).
  3. The spec was written at `28c56ec2` (2026-10-16), when the repository had no `crates/` folder (`git ls-tree 28c56ec2` lists `docs`, `rnd`, `scripts` and five files); `goodfetch-protocol` was added on 2026-10-18. Its statements about code were plans, and 5,333 commits later it has not been reconciled.

**What the area builds, and what exists** (verified: code, by `rg`; "none" means no match for the module, crate or setting name in `crates/` or `xtask/`):

| Part | Tickets | In code today |
|---|---|---|
| Plugin protocol, process Plugin host and gate (`plugin_host`, `plugin_gate`) | 13 (#810, #819, #827, #831, #833, #837, #842, #845, #850, #855, #861, #940, #948) | none; the report has an empty slot (`crates/goodfetch-engine/src/runs/report.rs:114`, `plugins: None`) |
| Confinement, three OSes, `plugin-shim` | 7 (#813, #816, #867, #873, #879, #884, #1077) | none; only Chromium's probe (`crates/goodfetch-engine/src/sandbox_probe.rs:1-4`) |
| OCI store, runtime cache, lockfile, resume pins | 6 (#889, #895, #928, #935, #981, #1036) | none; the browser cache's clean-up takes a `declared_by_plugins` list (`crates/goodfetch-engine/src/browser_cache/clean_up.rs:67`) |
| Signed index, provenance, approvals | 8 (#900, #907, #911, #916, #919, #924, #1069, #1074) | none; an egress class `PluginIndex` (`crates/goodfetch-engine/src/egress/configured_kinds.rs:39`) |
| Kind registry and Extractor | 1 (#823) | partly: `Extractor` trait, two built-ins, `content.extractor` as a closed choice (`crates/goodfetch-protocol/src/page.rs:1024-1037`) |
| Secret provider | 1 (#996) | partly: `SecretProvider` seam, six providers in `goodfetch-secret-providers`, `caller:` scheme (`crates/goodfetch-protocol/src/secret_reference.rs:27`) |
| Proxy provider | 1 (#1007) | partly: driver and four built-ins; no Plugin or handler form |
| Browser backend, Model, Decision, Challenge solver, Search, Code source, Notification channel | 7 (#973, #985, #992, #1001, #1013, #1019, #1023) | none (`rg` finds no `ChallengeSolver`, no `browser.backend`, no `SearchProvider`, no `NotificationChannel`) |
| SDK handlers | 4 (#1029, #1043, #1054, #1057) + #1140 | none: `HelloParams` has no `handlers` field (`crates/goodfetch-protocol/src/connection.rs:462-500`), and the TypeScript client answers every engine request as an unknown method (`sdks/typescript/collie-client/src/rpc.ts:194-199`). Codegen already emits one abstract class per kind (`sdks/typescript/collie-client/src/generated/plugins.ts:10-15`) |
| Settings-named Hooks, Script Hooks, lifecycle stages | 4 (#954, #958, #966, #1100) + 6 of #597 | none; `HookStage` has two sample entries only (`crates/goodfetch-protocol/src/sample.rs:136`, `crates/goodfetch-protocol/src/foxhound.rs:156`); no `script_host`; ADR 0104's four codes are absent from the catalog |
| Fetch backend | 5 (#1103, #1108, #1113, #1117, #1124) | partly: the built-in `Transport` seam |
| Sink kind, Bridge Sinks | 2 (#1129, #1134) | none; no Sink crate under `crates/foxhound/` |
| Conformance per kind, skew, docs, Journey, remote engines | #1082, #1088, #1092, #1062, #1168 | `conformance/` holds no kind suite |

**Needed earlier by other specs.** 47 edges leave #596 (30 distinct tickets, 12 of them #597's, one closed); 66 tickets outside area 7 depend on it transitively, 11 of them in #582 (Sinks) and 10 in #611 (Foxhound's SDK). The four that matter: SDK handlers (#1029 → #1346, #1348, #1354, #1122), the kind contracts (#823 → #814; #1007 → #898; #985 → #947), Linux confinement (#813, #816 → #250 → Code mode #1039) and the Sink kind (#1129 → #1169, #1176, #1491).

**Per ticket:**
- #823: split: registry, driver, built-in and SDK-handler adapters apart from the process-Plugin adapter; `content.extractor` becomes an open name.
- #1029: reorder: after #823's first half only.
- #1043: split: per kind, so one kind's handler does not wait for the other eight.
- #973, #985, #992, #996, #1001, #1007, #1013, #1019, #1023: split: contract and handler half, then Plugin half.
- #813: reorder: before #810; #816 with it.
- #954: update: line citation, the Page owner's counters, the chain's owner; then defer.
- #833, #940: update: `Run::charge`, `Run::reserve`.
- #873: update: the code's name is `executable_blocked_by_smart_app_control`.
- #1007: update: primitives against #898 and the built driver.
- The 34 of spec-plugins-4: reorder: to a later spec.

### #597: Plugin protocol, Foxhound

- **Delivers:** the Fetch backend and Sink kinds as process Plugins and SDK handlers, Bridge Sinks in rootless containers, and four crawl stages for settings-named Hooks. 15 open, 0 closed.
- **Verdict: split and reorder, with one merge.** `fetch.request` and `sink.deliver` as contracts with their SDK-handler adapters, and #1140, move to group (a). The process forms (#1103's and #1129's second halves, #1108, #1117, #1124, #1134) and the settings-named stages (#1144, #1150, #1154, #1158, #1164, #1165) move to (b) and (c). The stage names, wire contexts and codes that #1144 to #1158 define merge into the one Hook chain ticket (#1546).
- **Facts that drive it:**
  1. "A Sink written in the program" (#1169) has 16 area-7 tickets among its open blockers, among them `plugin add` over OCI (#889), the signed index (#911) and `plugin list` (#928), through the edge #1129 ← #1124 ← #212 ← #928.
  2. The crawl stages' wire contexts are assigned to #1144, which waits for Script Hooks (#958) and process-Plugin Hooks (#954), while Hooks in code (#1481, #1482) come earlier and need the same types.
  3. Its Record and outcome statements predate spec #2138, under which "A Record commits with its batch rather than its attempt's outcome" (`fable/data/specs/2138.md:150`).

**Per ticket:**
- #1103, #1129: split: contract and SDK-handler adapter, then the process form. #1129: cut the edge from #1124.
- #1140: reorder: after the two contract halves and #1029.
- #1144, #1150, #1154, #1158: update: stage names, contexts and codes move to #1546; cite `F5.*` and `F4.validations`; restate against spec #2138; then defer with #1164 and #1165.
- #1158: update: an outcome filter and batches.
- #1108, #1113, #1117, #1124, #1134: reorder: to the later spec; #1113's rule for a program's backend goes to #1140.
- #1168: keep; it needs only the names.
- Outside the spec: #1546: split and update (spec-plugins-2); #1485: cut the edge from #1144; #250: cut the edge from #819.

**Missing** (searched in `specs/` and `tickets/` for "in-process hook", "linked engine" with "typed", `request_ended` with "batch" or "filter", "after_response" with "lazy" or "on demand", Hook with "throughput" or "latency": only #253, a Script Hook's latency): a measurement of a Hook's and a handler's round trip in each form; a typed, unencoded path on a linked Rust engine; a body read on demand at `after_response`; a filter and batches for `request_ended`; how `release` reaches a one-function handler.

## spec-repo-proving

### #130 Repository, CI and release

- **Delivers:** the workspace, `xtask`, the three suites and their tiers, the egress deny, the release pipeline to every registry, Platform signing, the Size budget, the docs site. 31 open tickets, 20 closed.
- **Verdict: split.** Close what is built; keep a small live "local gate" spec; create a "first preview" spec; park the cadence machinery and the hosted CI.
- **Three facts:** (1) its body describes a CI that is switched off and never names the one that runs (finding 6); (2) every open release ticket chains behind an undecided signing fee (finding 1); (3) the first release is the last checkbox of its largest ticket (finding 2).

**Built and remaining**

| Group | Built (verified) | Remains |
|---|---|---|
| Workspace, lints, codegen, notices, affected, size, perf, compat | closed #132-#137, #201, #315-#319, #321; `xtask` is 57,961 lines, 77 top-level modules | #1719, #1726 |
| The three suites and their gates | `just quick`, `pre-merge`, `release`, `release-ci`, `merge`, `gate-backstop` (`justfile:919-1717`); incremental local gate (ADR 0135) | #1786, #1822, #1936, #2040; hosted tiers off |
| Release pipeline and registries | nothing: `xtask` has no `release` command (`xtask/src/main.rs:105-419` lists none; `ReleaseSuite` at :304 is the test matrix) and no workflow builds or publishes | #138-#141, #143, #144, #202, #203, #205, #207 |
| Signing and Platform signatures | nothing | #142, blocked on a decision |
| Size budgets | `xtask size` estimate, increase, ceilings | #203, #204 (merge-queue wiring) |
| Docs site | `website/` holds a README only | #149, #150 |
| V8 | no manifest depends on `v8` | #210 |

**Hosted CI switched off today.** `gh api` shows 10 of 11 workflows `disabled_manually`; only `release-suite.yml` is active, on `workflow_dispatch` alone (`.github/workflows/release-suite.yml:47-48`), and three of its jobs wait for an unregistered runner (`:517,:606,:699`). Tickets written for the switched-off system: #146 (nightly tier), #204 and #206 (merge queue), #208 (nightly daily-channel job), #209 (Cloud Run, declined), #147 and #313 (self-hosted runner jobs), #1562 (Lima VM for a pull-request tier that no longer runs on Actions), #320 (private fuzzing workflows), #1534, #149's deploy on push. #145, "Merge queue and the full platform and runtime matrix", is closed though no workflow triggers on `merge_group` (it appears once, in a comment, `release-suite.yml:43`).

**Can an implementer find a decision in 175 KB?** No. The body is 767 lines, with single bullets of 3 KB (line 401). It "decides nothing an ADR decides" (130:5), so it is a second copy of about 40 ADRs, and the copy has drifted: 17 mentions of the merge queue, none of `just merge`, the gate host, `xtask gate` or the backstop. The implementer of #138 needs about 3 KB of it (the Prepare bullet, 130:303, and Seam A). Move out: user stories of built work (31 KB), "CI tiers" (26 KB, superseded by `TESTING.md`'s Checks by role), Further Notes' history (13 KB), the docs site (10 KB, to its own spec), private-period minute budgets (to ADRs 0108 and 0135, where they already are).

**Per ticket**

- `#138: keep`: first-release core.
- `#139: split`: branch cut and refusals now; backports and the patch format check with patches.
- `#140: update`: first plan covers crates.io, npm, PyPI and the GitHub Release; OCI tags, charts, tap, installers and the 2 GiB split move to later tickets.
- `#141: update`: add `blocked_by #1936` (it builds Windows x64 and arm64; the engine does not compile for Windows today, #1936); replace merge-queue wording.
- `#142: reorder`: behind the owner's signing decision (finding 1).
- `#143: reorder`: the nightly channel after the first preview, not before it.
- `#144: split` in four (finding 9).
- `#146, #204, #206, #208, #209: update`: restate for the local gate, or park under "once public".
- `#147: merge into` the one-harness decision; its title says "reference host", its body the owner's machine.
- `#148: update`: "fails all green" names a disabled workflow.
- `#149, #150: reorder`: to a docs-site spec; nothing in a first preview needs versioned Docusaurus.
- `#202: split`: one default image from five tags, charts and the seccomp profile.
- `#207: reorder`: later; the first preview uses the committed seed set the ticket already allows.
- `#210: split` (finding 7).
- `#320: update`: contradicts the spec on push fuzzing (finding 10); not a blocker of a `0.x` preview.
- `#1562: update`: superseded in part by ADR 0135's amendments.
- `#1936: reorder`: first; `#1719, #1726, #1786, #1822, #2040: keep`: these are the running CI's real work.

### #152 Proving ground and conformance

- **Delivers:** the Proving ground (pages, tasks, oracle), the conformance harness and result document, and `bench/`, ADR 0025's benchmark. 27 open tickets, 18 closed.
- **Verdict: change.** The Proving ground and harness halves are built and sound; the `bench/` half (17 tickets) should be rewritten around the harness that exists, with a publishable host class and families that an outsider credits.
- **Three facts:** (1) `bench/` holds one README (`bench/README.md`) while `xtask/src/compare` is 4,714 lines and running; the body never mentions `just compare` (0 matches); (2) by ADR 0076's amendment of ADR 0025, nothing may be published before revenue; (3) every campaign ticket (#185-#189) waits on SDK and feature tickets of step 14.

**Built and remaining**

| Group | Built | Remains |
|---|---|---|
| Proving ground pages and oracle | 31,978 lines: crawl families (`src/crawl/*.rs`, 15 modules), extraction, portal and actionability, incidents, encodings, logins, Fake model, forward proxy, DNS fixture, hostile pages, Access rung 1 (#158-#167, #311, #312, #1536, #1538) | #328, #1535, #1537, #1539, #1540; the online copy #168 (`Copy` has one variant, `Local`, `proving-ground/src/command.rs:60-64`) |
| Conformance suites | harness, result document, protocol target; suites `clients`, `cloud-readiness`, `console`, `delivery`, `fetch`, `page`, `protocol`, `reset`, `self-test` under `conformance/` | Plugin target #171, gate mode #211, `plugins test` #212 |
| Benchmark of ADR 0025 | none in `bench/`; `just compare` (ADRs 0134, 0138) outside the spec | #173-#189, #313, #147 |

**What the Proving ground carries today, and what not**

- **Carries:** crawl correctness (scope, traps, statuses, sitemaps, parameters, pacing, limits, duplicate fetches, read from observations), action reliability (portal and actionability tasks with Effects judged server-side), extraction conformance (a known page gives its known forms), HTTP incidents, transport and fingerprint observation, AI plumbing through the Fake model.
- **Does not carry:**
  - *Throughput headroom.* Pages of the timed site are about 0.5 KB (`scale.rs:178-218`); the server runs on the tool's own machine; its one throughput measurement served 542 to 2,985 pages/s at a 1-minute load of 552 and compared itself with Crawlee alone at 52 to 125 pages/s (`proving-ground/measurements/scale/runs/2026-10-19-local-controlled.json`); `compare` has no check that the server is not the ceiling.
  - *Extraction quality.* 418 lines of generators and three TOML files of hand-made pages: fixtures from Goodfetch's own templates, not the web's variety.
  - *Stealth.* Rung 1 is self-hosted probes; rung 2 needs #168 and vendor accounts.
  - *AI success.* The Fake model's answers "depend only on the request and the seed" (152:194), so it proves the loop, not a model's success rate.

**Per ticket**

- `#173-#176, #179: update` after the one-harness decision (finding 5); `#179` also drops its wait on #149.
- `#177: update`: add the publishable host class (finding 3).
- `#178: reorder`: it blocks #237, the governor's default ceilings, so an engine default waits for a TypeScript port; the search can run on `compare`'s runner now.
- `#180-#183: update`: 15 competitors at once; name a first set (Spider, Crawlee, Scrapy, Playwright, Stagehand, Crawl4AI, Firecrawl).
- `#184: split`: a CLI-surface row is possible today (`compare` already drives Foxhound's Attached engine, `xtask/src/compare/foxhound.rs:1-5`); the SDK rows wait for #1467.
- `#185: update`: declare page-size distribution, site sizes and host counts (finding 4).
- `#187: split`: 17 use cases in four combinations in one 2.9 KB ticket; start with three and add tokens per verified task.
- `#313: update`: a nightly on an unregistered runner; the series runs nowhere.
- `#328, #1535, #1537, #1539, #1540: reorder`: each to the spec whose feature needs it, by the spec's own rule (152:198). #1537 (x402 on a local chain) serves a platform feature no competitor's user asks for; last.
- `#168, #171, #189, #211, #212: keep`, later.

## spec-scheduling-hostgate

### #588 + #589 Scheduling, Collie (one spec in two bodies)
- **Delivers:** a scheduler in the Daemon in a new crate `goodfetch-schedule`: a Schedule store, `schedule.*` on every surface, cron, interval, Watch and after-a-run triggers, overlap, catch-up, period Limits, auto-pause, retention, Schedule files, an active-major marker, one firing Lead Daemon in a group, a conformance suite. 26 open tickets (20 + 6), none built: `rg -i schedul` over both `src` trees finds only reserved tags, a routing starter and the Daemon's hold hook.
- **Verdict: split in three and reorder** (finding 2). Keep ADR 0036's design for the middle part.
- Facts: (1) no open-source framework has it: Spider's `cron` is an in-process loop that calls `crawl()` again (`spider@v2.53.9 spider/src/website.rs:15245-15276`), Scrapy points to Scrapyd (`scrapy@2.20.0 docs/topics/deploy.rst:16-28`), Firecrawl keeps monitors in its API server (`firecrawl@v2.11.0 apps/api/src/routes/v2.ts:484-544`); so it adds to "complete" and nothing to "efficient" or "performant". (2) Its chain waits on five things that do not exist: a Recipe or code-free start (#1209, #1251 block #876), a Notification channel (#1385 blocks #908), accounts and named tokens (#1131, #1151 block #890), Daemon groups (#242, #243), a Verdict other than `verified`. (3) It is written against `7959a5a2` (2026-10-16), a Console and milestones.

### #590 Scheduling, Foxhound
- **Delivers:** crawl Schedules, and change tracking of Records against a Baseline (`change_tracking.baseline`, marks, missing Records, the report, the "records changed" Notification, the retention veto). 7 open tickets.
- **Verdict: split.** #1033, #1040, #1045, #1049 move to the Collection spec (#581), unchained from the scheduler; #1025, #1053, #1060 stay.
- Facts: (1) the spec itself says any program may set the Baseline (story 207), yet #1033 is blocked by #1025 and #946; (2) Firecrawl has `changeTracking` as a scrape format (`firecrawl@v2.11.0 apps/api/src/controllers/v2/types.ts:373-374`), Crawlee and Scrapy have nothing: this is where a crawler leads; (3) five tickets in four specs hold the same behaviour (finding 9).

### #2023 Host gate
- **Delivers:** a Plugin kind an Operator policy or the composition supplies; the engine asks it before each request to a site; it admits, holds with a label or refuses with its reason, and hears each outcome. 13 open tickets.
- **Verdict: keep the design; build #2024 and #2025 with the refactor, the rest when a host exists; drop #2034 until Plugins exist** (finding 8).
- Facts: (1) who needs it: Goodfetch Cloud's gateway and a team's shared Daemon; the linked #1670 and #1671 cite the gateway spec #586. Story 8 says a person's own engine gains nothing. (2) No framework read has an operator's gate against its own callers: Scrapy's and Crawlee's throttles are the program's own (`scrapy@2.20.0 scrapy/settings/default_settings.py:25,50`); Firecrawl's are in its API server, outside the scraper (`apps/api/src/routes/shared.ts:271` blocklist, `apps/api/src/lib/concurrency-limit.ts:26` per-team queue). (3) The process form cannot be built (#2034 waits on #819, #823, #827, #831, #900, #171), and its one instance per Run sits badly with a limit across Runs.

### #1749 Console removal
- **Delivers:** removes the served Console from engine, executables, protocol, workspace, gates and documents. 8 open tickets, 0 closed. The Console is fully live today: `crates/goodfetch-collie/build.rs:12-14`, `src/console_build.rs:9-11`, engine modules `console`, `content_origin`, `people` and `people_operations` of 3,932 lines, 181 files and 30,484 lines under `console/`.
- **Verdict: keep, move to the front, change four things** (findings 1, 3, 4, 5, 6, 7).

## spec-security

### #563, Collie part 1 (stories)
- **Delivers:** 93 user stories for the egress policy, endpoints, certificates, Secrets, the Audit log, switchable controls and their tests. 12 open tickets, 9 closed.
- **Verdict: change.** Keep the stories; correct three.
- **Facts:** (1) story 70 promises `audit verify` reports "any edit, deletion, reordering or truncation", which an unkeyed chain cannot (finding 8). (2) Story 74 lists the browser sandbox as "switchable per run", and #564's table says "configuration, Operator policy only". (3) Story 64's sealed run state exists as a key with nothing sealed (finding 7).

### #564, Collie part 2 (implementation)
- **Delivers:** the engine modules, settings, Error codes and tests for part 1. 42 open tickets, 15 closed.
- **Verdict: change, then split.** Rewrite the merged tickets to their remainder (finding 5); take the placeholder chain (#654 to #657) and the egress remainders out as the part a first release needs; leave the Exposed Daemon, the Daemon group and webhooks behind.
- **Facts:** (1) its relay answers credentials "at the engine's interception", which keeps `Fetch` on for every request (finding 1). (2) "The threshold is fixed … since masking costs nothing at run time" holds only with no value: one value makes every Connection's lines scanned (`rpc/connection.rs:517`). (3) Its "Milestones (shape)" paragraph scopes stories by M1 to M4, which `rollout-order.md` says never scope a run.
- **Load-bearing statements checked:** hash chain and head file, true (`audit.rs:538-547`, `:732-740`); XChaCha20-Poly1305, true (`run_key/sealing.rs:128`); one automaton "rebuilt only when a value joins", three automata, engine-wide, also rebuilt when a Run ends (`mask.rs:129-137`, `:450-457`); `webhook_signing`, absent (found only in test support's canaries); `security.field_encryption` and `security.secure_delete`, declared and read by nothing outside the protocol crate (search).

### #565, Foxhound
- **Delivers:** the egress policy at the Frontier and the HTTP tiers, Secrets per Label and in Hooks, Sinks as endpoints, Politeness records, retention and erasure. 21 open tickets, 3 closed.
- **Verdict: change.** Sound and mostly built; its text is behind the code and two decisions.
- **Facts:** (1) "refused with ADR 0116's `path_not_writable`" (line 109, and #683), where the engine declares `path_unsafe` for the same hazards (`hostile_input.rs:164-181`). (2) Its robots.txt mark is unconditional in the spec; D8 of 2026-11-01 made it the setting `site_preferences.mark_robots_txt_ignored`, off by default (`crates/goodfetch-protocol/src/foxhound/settings.rs:364-366`). (3) #676, #677 and #1772 wait for #2167 with native edges, which is right: step 3 rewrites the code they change.

### Ticket verdicts

- #616, #617, #625, #627, #631, #632, #634, #635, #636, #642, #644, #649, #676, #678, #682, #684: update: merged as "Part of"; state the remainder (finding 5).
- #681: update: its limits are built in the tiers; what is left is the proof on the Proving ground's huge pages.
- #618: update: the key's destruction is built; the two switches have no reader (finding 7).
- #1895 (spec #1838): update: its free state cannot be reached as worded (finding 1).
- #1638 (spec #579): reorder: hold until decision 2.
- #2102: reorder: before #2300 (finding 9).
- #2282: update: add a Collie cell with every switchable control off.
- #683: update: `path_unsafe`, and make it `check_path`'s first caller.
- #684, #1649: update: both carry D8; spec #565's text does not.
- #642: update: "or per run" contradicts #564's table.
- #1690: update: no `ready-for-agent` label.
- #650: update: add the advisories behind findings 4 and 6 once fixed, as its "stated place" asks.
- #666, #692: reorder: after Notifications and Sinks exist; nothing calls `webhook_signing` before.
- #1624: reorder: blocked by a `btls` release, with no ticket to wait on; mark it so.
- #779, #780, #781, #1249, #1441, #1537: cut from the first release (finding 10).
- #757, #859, #210, #250, #251, #253, #958, #1039, #1046, #1375, #1430: reorder: deferred (finding 10).
- create: an off state for a Collie page's robots.txt read (finding 2); a DOM depth cap before htmd (finding 4); a Mask per Connection (finding 6); the robots.txt group rule (finding 11); the Audit chain's key, if decision 4 says so.

**Missing, beyond those:** a register row for the relay (bytes copied and connections per page) and one for the bundle per document, so their off states can be proved free; no row counts either today.

## spec-selfhost-cloud

### #583 Self-hosted deployment and operations, Collie: 24 open, 2 closed. Verdict: split

Delivers the deployment template set (`init --deploy`, six targets), one Helm chart source, the seccomp and AppArmor profiles, the edge rule, `host_platform`, container cases and the guides.
1. Nothing of it is in the tree: no Dockerfile, chart, Compose file or seccomp profile is tracked (`git ls-files` finds only `ci/apparmor/*`).
2. It deploys a Daemon with a Console, accounts and a bootstrap link; the code's `daemon run` serves no Console and binds loopback only (`foreground.rs:184`, `:516`), and ADR 0137 removed the Console.
3. Five tickets build for Daemon groups (#1285, #1290, #1292, parts of #1298 and #1330), of which no line exists.
The body (55 KB) carries 45 ADR numbers in its first paragraph, twelve "choices confirmed" and seven "follow-ups for other areas" that no ticket tracks; move those out, the decisions an implementer needs are findable.

### #584 the same, Foxhound: 10 open. Verdict: change, following #583's split

Foxhound's names in the templates, the rendering check, Foxhound's smoke run, the Helm upgrade under a Partitioned crawl, crawl handlers on edge runtimes, the `warc` label.
1. #1357 is blocked by 15 open tickets, among them #243, #247, #248, #249, #436 and #672: it is the last ticket of the whole area and tests a Daemon group.
2. "Foxhound's `-slim` serves the HTTP fetch tiers" is the one image a crawler's user wants first, and it waits behind the whole chain.
3. #1366 depends only on #1031 and can run early.

### #586 Cloud-readiness contracts, Collie: 24 open, 1 closed. Verdict: split

States what Goodfetch Cloud's gateway will rely on as a conformance suite with two targets, adds caller-held stores (`$/slice`, `$/usage_report`, `$/identity_load`, `$/identity_save`), `engine.shared_host`, thirteen gateway duties.
1. Its first sentence: "Goodfetch Cloud does not exist yet, and V1 ships without it"; the only consumers of the new messages in this repository are a test stand-in and the harness.
2. The part already built (Stub gateway, routing, 14 cases) is sound; the unbuilt part is 21 tickets of contracts for a gateway nobody has written.
3. 40 mentions of the Console; stories 42 to 48 and tickets #1410, #1420 serve it.
Three statements are false today: "Each store then has three built-in backings" (the ledger has one, `crates/goodfetch-engine/src/ledger.rs:1-11`; no `identities` module exists); "An Attached engine refuses `detached`" (no `detached` start exists in `crates/goodfetch-protocol/src`); the Stub gateway is "area 12's", an area ADR 0137 dissolved. True: the private endpoint reported at `hello` (`connection.rs:581-586`), the gateway mark (`connection.rs:57-61`), `$/cancel` and `$/credit` (`connection.rs:34`, `events.rs:32`), the gateway target kind (`crates/goodfetch-conformance/src/protocol/gateway.rs:49-101`).

### #587 the same, Foxhound: 11 open. Verdict: defer whole; re-home three tickets if ADR 0055 is reversed

A Partitioned crawl with one engine per Partition relayed by the gateway (`$/partition_assign`, `_forward`, `_deliver`, `_map`, `$/allowance_slice`), Foxhound's values in the caller-held ledger, Politeness across per-run engines.
1. "Foxhound's `partition` crate (area 3's, under `crates/foxhound/`)" does not exist (`ls crates/foxhound/`: crawl, dataset, fetch-tier, foxhound, frontier, session-pool, sql-tab), nor does a Politeness store client (no Valkey or Redis dependency in `crates/`).
2. Its Partition relay through the caller is the leanest design in the tracker for one crawl on several machines; it deserves to be the first transport, not the second.
3. #1455 and #1416 need two engines and a Valkey, not a gateway.

### What these specs build, grouped (each of the 69 tickets counted once)

| Group | State in code | Tickets here |
|---|---|---|
| Daemon as a per-user service on each OS | **Built** (`daemon/service.rs:1-22`; `daemon install` in `daemon_command.rs:56-64`). The system unit for a VM is not | 1: #1302 |
| Exposed Daemon: TLS, tokens, people and roles, passkeys | **Not built.** Non-loopback refused (`foreground.rs:516`); `Principal` has one variant, `OsUser` (`people.rs:63-66`); no WebAuthn or OIDC outside `goodfetch-cdp`'s generated types. Loopback WebSocket is built (`foreground.rs:195`). Builders are elsewhere: #667, #1125, #1131, #1138, #1147, #1151 | 6: #1290, #1334, #1410, #1426, #1429, #1432 |
| Daemon groups, Lead Daemon, Group backups | **Not built**: `lead_unreachable`, `run_moved`, `secret_provider_not_shared`, `partitions_need_group` appear in no file of the protocol or engine crates | 4 whole: #1285, #1292, #1357, #1362; 23 more depend |
| Ops listener, metrics, OTLP | **Built** (`ops.rs`; storage metrics `crates/goodfetch-protocol/src/storage.rs:87-114`; OTLP `crates/goodfetch-engine/src/otlp.rs:48-82`). `goodfetch.cpu.throttled` and `host_platform` are not; the `/dev/shm` fallback is, in the page crate | 4: #1268, #1306, #1330, #1366 |
| Containers, Kubernetes, Helm | **Not built** | 13: #1260, #1262, #1265, #1271, #1276, #1279, #1283, #1288, #1298, #1324, #1337, #1340, #1343 |
| Lambda, Cloud Run, edge runtimes | **Not built** | 9: #1309, #1312, #1316, #1319, #1321, #1347, #1350, #1353, #1355 |
| Upgrades of a running Daemon | **Built on a machine**: handover to the major's pick (`daemon.rs:392-415`), `upgrade-files` (`upgrade.rs:1-23`). Chart upgrades are not | counted above: #1298, #1357 |
| Browser host | **Not built**: no `browser-host` command in `crates/goodfetch-collie/src`; only lifecycle table states (`crates/goodfetch-page/src/sessions/lifecycle.rs:167-170`, dead code by `:112`) | 2: #1295, #1414 |
| Conformance suite and Stub gateway | **Partly built**: gateway target, 14 cases in 4 capabilities (`cases.toml`), `TESTING.md:90`. The engine target is not | 9: #1370, #1374, #1404, #1418, #1420, #1423, #1435, #1457, #1691 |
| Contracts for Goodfetch Cloud | **Not built**: `shared_host`, `caller_store`, `gateway_unsupported` appear in no crate | 21: #1377, #1379, #1383, #1386, #1390, #1393, #1397, #1399, #1402, #1407, #1412, #1416, #1438, #1441, #1443, #1446, #1448, #1450, #1451, #1453, #1455 |

### Framework or hosted service: what competitors ship (verified in the clones)

- **Container files:** Playwright (`microsoft/playwright@v1.65.0 utils/docker/Dockerfile.noble`, `utils/docker/seccomp_profile.json`), Firecrawl (`firecrawl/firecrawl@v2.11.0 docker-compose.yaml`), browser-use (`browser-use/browser-use@1.0.0 Dockerfile`), crw and crawlberg (Dockerfiles), Crawlee (Dockerfile templates only). Spider and Scrapy ship none.
- **Helm chart:** only Firecrawl, as an example bundling Redis, PostgreSQL and RabbitMQ (`examples/kubernetes/firecrawl-helm/README.md:3-12`).
- **Several machines:** Spider has a stateless worker (`spider-rs/spider@v2.53.9 spider_worker/src/main.rs`, 562 lines, feature `decentralized` at `spider/Cargo.toml:255`); Firecrawl is an API with queue workers; Scrapy, Crawlee, Playwright and browser-use have nothing in the framework (scrapyd is a separate job daemon with no shared state: from memory, not read).
- **People, roles, passkeys, OIDC sign-in:** none. Every `oidc` hit in the ten clones is npm trusted publishing; Playwright's WebAuthn hits are its virtual authenticator for testing pages. Firecrawl's self-hosted sign-in needs Supabase and is off (`SELF_HOST.md:47-48`).
- **A control plane over several machines, or contracts for a hosted service, inside the framework:** none.

So a framework's user needs: the image, the seccomp profile, Compose, a system unit, a single-pod chart, probes and metrics (built), drain (built), a remote engine by configuration. The Daemon group, people and roles, and the caller-held stores belong to an operated service.

### Keep, defer, cut (all 69)

- **Keep, a framework user's need (22):** #1260, #1262, #1265, #1268, #1271, #1276, #1279, #1283, #1288, #1290, #1298, #1302, #1324, #1330, #1337, #1340, #1343, #1366, #1370, #1426, #1429, #1691.
- **Defer, in scope, waits for the SDKs, #229, #753 or #667 (13):** #1295, #1306, #1309, #1312, #1316, #1319, #1321, #1347, #1350, #1353, #1355, #1362, #1423.
- **Defer until Goodfetch Cloud's gateway is being written (19):** #1374, #1377, #1379, #1386, #1390, #1393, #1397, #1399, #1404, #1407, #1412, #1414, #1418, #1432, #1435, #1438, #1441, #1443, #1453.
- **Merge (4):** #1383 into #218, #1402 into #652, #1416 into #240, #1455 into #241.
- **Cut (7):** #1410, #1420, #1457 (the Console); #1334 as written; #1285, #1292, #1446 with ADR 0055.
- **Rewrite (1):** #1357, as a chart upgrade of independent pods under a crawl.
- **Re-home if ADR 0055 is reversed (3):** #1448, #1450, #1451.

### Ticket verdicts (only those that need something)

- #1260: reorder: first of the area; add it as a blocker of #202 and #1425.
- #1262: split: template set and Compose file rendered by `xtask`; the `init --deploy` flag after #1422.
- #1265: update: add #667's upstream half; a Client on the host must connect; drop accounts, bootstrap link, merge queue.
- #1268: update: the fallback exists in the page crate; see finding 10.
- #1283: update: `unconfined` is `privileged`; the Security Profiles Operator part can wait.
- #1285, #1292: cut with ADR 0055; the `replicas` refusal without a Politeness store moves to #1276.
- #1288: split: policy `ConfigMap` and Secret references stay; `accounts.*` goes to spec #1937.
- #1290: split: `Service`, Ingress, TLS, `NetworkPolicy`, `ServiceMonitor` stay; peer link, per-pod `advertise_url`, `hosts.console` and `hosts.content` go.
- #1298: update: `helm test` by IP; drop #1292.
- #1302: update: the persistent token sentence; reuse `ci/apparmor/goodfetch-chrome-for-testing`.
- #1312: update: drop "Console key, sign-ins".
- #1324, #1330: update: the target table lists what CI deploys today; drop Group backups.
- #1334: cut as written (finding 4).
- #1340: update: keep the rendering check and the refusal; drop Daemon group wording; the Browser host part waits for #753.
- #1357: update: rewrite without #243, #247, #248, #249, #436, #672.
- #1362: split: `-slim` and the Politeness store now; Partitioned crawls over pods after decision 1.
- #1366: reorder: runs once #1031 lands.
- #1370: update: built; close after checking its six added items.
- #1379: split: start by `runId`, labels and `clean_up.version` are area 3's and #1230's; detaching waits for a gateway.
- #1383: merge into #218. #1402: merge into #652. #1416: merge into #240. #1455: merge into #241.
- #1386, #1397, #1446: update or cut (finding 7).
- #1410, #1420, #1457: cut (finding 4).
- #1414: update: `hello.run` needs a builder in #756.
- #1429: update: drop blocker #1399.
- #1432: update: drop "a Daemon group member".
- #1448, #1450, #1451: reorder beside ADR 0054's tickets if decision 1 is (c).
- create: a `kubernetes_job` target (finding 6).

### ADR 0055: the count, and what reversing it loses

- **Count.** Of these 69 tickets, 27 reach a Daemon group ticket (#242 to #249, #436, #672) through `blocked_by`: 7 directly (#1285, #1292, #1330, #1357, #1386, #1397, #1446) and 20 through them. By spec: #583 5, #584 4, #586 11, #587 7. Across the tracker, 48 open issues reach one, beside the 10 that build it (computed from `index.tsv`).
- **Of the 27:** 3 would be cut (#1285, #1292, and #1446 once one transport remains), 10 reworded (#1290, #1298, #1330, #1340, #1357, #1362, #1386, #1397, #1432, #1450), 14 only lose a blocker.
- **Lost:** Limits that hold across several Daemons of one team; Schedules that fire once across pods; a Client reaching any pod and being forwarded (`run_moved`); a run handed to another pod on scale-down and `runs adopt`; the group Run index; Group backups and promotion; one Audit log for the group.
- **Not lost:** per-domain and per-proxy Politeness across machines (the Politeness store, #240 and #241, needs no group); a run resumed on another machine (#218, #229); drain; one crawl on several machines, if ADR 0054 rides #587's caller transport.
- **Already gone:** accounts, passkeys, sign-ins and the Console key, which were a third of what the Lead Daemon held (ADR 0055 line 30), left with ADR 0137.

### The Console

56 mentions in the specs (#583: 8, #584: 0, #586: 40, #587: 8) and 41 in 14 tickets: #1288 (2), #1290 (2), #1312 (1), #1334 (5), #1377 (2), #1393 (1), #1404 (3), #1407 (2), #1418 (1), #1420 (12), #1429 (1), #1691 (1), #1435 (2), #1457 (6). #1420 and #1457 exist only for it; #1334's outcome is "reaches their Console from elsewhere"; #1410 builds cookie sign-in without naming it. Spec #1749 (story 32) removes the Console conformance suite that #1420 extends, and no edge joins them.

### What a first public release needs from here

- **Service install:** built. **Ops endpoint:** built; #230 (spec #213) closes it out.
- **A container:** #1260 (no open blocker), the image half of #202 (spec #130), #1262's Compose file, #1265 with the upstream-TLS half of #667, #1271. Then #1302 and the single-pod chart (#1276, #1279).
- **Where they sit:** all in step 14, "Features", of `docs/agents/rollout-order.md:43`, which gives the feature specs no order. #1262 waits for the `init` starter #1422 (four open blockers); #1265 for `connect()` #1259, #206 and #202, which waits for the release build (#141, #143).

## spec-site-access-collie

### #576 (part 1: problem, solution, 113 stories)
- **Delivers:** the user-facing contract of Collie's page, Sessions, logins, Clean-up, lending and remote browsers. 5 open tickets (#703, #721, #722, #724, #726), 0 closed.
- **Verdict: change.** Keep the stories; add the missing ones and re-home the tickets (they are implementation tickets of part 2).
- **Facts:** (1) no story carries ADR 0085's locator composition (`filter`, `and`, `or`), so no ticket does; (2) story 57 promises Firefox and WebKit "with the same guard", which #739's own note says cannot run as designed; (3) the capability is Playwright's and Stagehand's core, so the spec serves the goal; nothing in it is a platform feature.

### #577 (part 2: crates, modules, catalog)
- **Delivers:** the page crate's modules, the Clean-up crate and the catalog entries. 50 open tickets, 17 closed.
- **Verdict: change, after the rework.** Rewrite as one spec read at the commit the rework ends on, with an `Existing code` list; close 14 tickets on what merged.
- **Facts:** (1) written "against `main` at `28c56ec`", before any of this code; its module list (`gestures`, `page_states`, `turns`, `sources`, a Session-level driver whose `connect()` "yields the browser's CDP connection") is neither the built crate's (`pages`, `page_events`, `pool`, `borrowed`, `browser_fetch`, `egress_relay`) nor ADR 0146's owners; (2) 14 of its open tickets are merged (finding 2); (3) only #723 waits for the rework.
- **Stale statements, checked:** "`Runtime` never enabled" (line 27) against `page_events.rs:507`, which enables it for a listening `page.on`; "`--force-webrtc-ip-handling-policy` … a Session with a local address" (line 29) against `launch/arguments.rs:55` and `:159`, which pass `--webrtc-ip-handling-policy` to every browser; "never polling" for the utility-world route (line 28) against #739's note; the Clean-up crate holding `hiding` and `consent` against `goodfetch-page/src/hiding.rs` and `consent.rs`; "each driven page gets `Emulation.setFocusEmulationEnabled`" holds (`driver.rs:953`).

### #578 (part 3: settings, codes, tests)
- **Delivers:** keys, defaults, Error codes, the test seams and Journeys. 1 open ticket (#728).
- **Verdict: keep, merged into the rewrite of #577.**
- **Facts:** (1) its seam (the protocol, through SDKs and `tests/it`) is the one the built tests use; (2) "the Session-level driver … `connect()`, which yields the browser's CDP connection" is already marked for amendment by ADR 0146; (3) its Further Notes still schedule stories by milestone, which ADR 0136 says never scopes a run.

### #594 (part 4: state tables)
- **Delivers:** the Session's and the Page's states, events and allowed transitions. Its one ticket (#731) is closed; the spec stays open as a reference.
- **Verdict: keep until #2265 and #2277 land, then close into the module's documentation.** ADR 0146 does not replace it: "The Session's and the Page's transition tables stay where they are, and their owners apply them", and it adds the Spare state and the fell-behind event.
- **Facts:** see finding 11.

## spec-test-infra

### #325 (part 1, foundations): 14 open tickets
- **Delivers:** test support, `goodfetch-test-env`, suite tools, crash testing and the Simulation, Journeys, the Feature inventory.
- **Verdict: change.** Close it as a spec once #1590's runs are done; keep 6 tickets, defer 5.
- **Facts:** (1) Its Problem Statement says "No Journey file, Journey type, catalog check or Journey helper exists yet" and "nobody has built `xtask features`"; both exist (`journeys/J-001.toml` to `J-032.toml`, `xtask/src/features/report.rs:75`). (2) #346, #354 and #355 are built (`xtask/src/journeys/select.rs:89`, `justfile:255-268`, `xtask/src/journeys/report.rs:3`) and stay open only for real-run criteria that #1590 already carries. (3) Its five Simulation tickets (#356 to #360) serve Daemon groups and Partitioned crawls, which do not exist; `goodfetch-simulation` exists only as a ban proof (`ci/proofs/product-bans/goodfetch-simulation/Cargo.toml`).
- **Stale:** "J-013 to J-024" (32 files exist); `xtask budgets` "reads the GitHub Actions API until the store exists" (`xtask/src/budgets.rs:2` reads the results store); the `screen:` generator (ADR 0137 removes it; `xtask/src/features/screen.rs` still present, #1754 removes it); every "workflow", "merge queue" and "cache-warming job" sentence (ADR 0135: the gate is local).

### #326 (part 2, surfaces): 23 open tickets
- **Delivers:** the Scripted engine and its players, Client conformance tooling, the CLI helper, install harness, MCP, adapter and Integration harnesses, Console fixtures, docs-site tools, accessibility and visual helpers.
- **Verdict: split and dissolve.** No ticket of it should run as a spec: each open ticket belongs to the feature spec whose first tracer needs it.
- **Facts:** (1) All 23 open tickets build tooling for a surface that does not exist (Python SDK, TypeScript SDK, MCP server, adapters, Integrations, docs site samples). (2) About a third of the spec body (stories 97 to 108, 114 to 120) describes Console tooling that is built (`test-support/typescript/src/accessibility.ts`, `protocol-adapter.ts`, `visual-config.ts`, `xtask/src/screenshots/tolerance.rs`) and that spec #1749 removes (its stories 28 to 30). (3) It carries 84 blocking edges to 50 tickets of other specs; see finding 4.
- **True to code:** `goodfetch-scripted-engine` has `stdio`, `socket`, `tcp` (`crates/goodfetch-test-support/src/bin/goodfetch-scripted-engine.rs:91-97`), no `http` (#421 open, correct); `playScript` exists (`test-support/typescript/src/play-script.ts`), `play_script` does not (no file in `test-support/python/src/`, #394 open, correct); `xtask clients check` exists (`xtask/src/main.rs:129`); `xtask docs-samples` and `xtask mcp` do not (`xtask/src/main.rs:107-380`).

### #327 (part 3, AI, security, upgrades, performance, Chromium): 35 open tickets
- **Delivers:** Scripted model, Model recordings, Evaluations; probes, SSRF, endpoint and canary helpers; upgrade and skew harnesses; the resident-memory check; the Goodfetch Chromium gate; the verification table and owner approvals.
- **Verdict: split.** Its M1 security and memory parts are built; the 26 tickets left for AI, upgrades and Chromium move under their feature specs; 7 hygiene and decision tickets stay.
- **Facts:** (1) `bench/` holds one README (`git ls-files bench` = 1 file) while #325 calls Seam D "area 2's existing Seam 2"; #413, #417, #420 and #423 rest on it (their `blocked_by` names #173, open, so the edge is right and the spec text is wrong). (2) No Model provider interface exists (#820 open), so the 11 AI tickets have nothing to attach to. (3) `compat/releases.toml:3` says "nothing is released yet": the four upgrade tickets would test the current build against itself.
- **Stale:** the verification table lists facts already settled (TLA+ pair, LazyFS: ADR 0060's notes of 2026-10-19 and 2026-10-21); "Owner approvals pending" duplicates #392, whose seven boxes are all ticked.

### The 72 open tickets by what they build

| Group | Open tickets | State | Citation | Verdict |
|---|---|---|---|---|
| Simulation and model checking | #344, #356, #357, #358, #359, #360 | partly: crash layer and 2 of 5 models built; no Simulation, Fault plan, Toxiproxy, trace writer | `invariants.rs:74`, `test-support/models/run-fencing/`, `slices/` | #344 keep (close on Run A); #356 to #360 defer to the Daemon group spec, except a new one-host ticket (finding 1) |
| Journeys and Feature inventory | #346, #354, #355, #403, #405, #1549, #419, #430, #1635 | built for Rust and Playwright; Vitest and pytest wrappers, later generators not | `xtask/src/journeys/select.rs:89` | #346, #354, #355 close into #1590; #1635 keep now; #403, #405 move to the SDK tracers; #1549 defer with MCP; #419, #430 merge (finding 4) |
| SDK, CLI and MCP harnesses | #394, #399, #401, #408, #410, #412, #414, #416, #418, #421, #422, #424, #426, #428, #442 | Rust and TypeScript side built; Python, install, MCP, adapters, Integrations not | `goodfetch-scripted-engine.rs:91-97` | move #394, #399, #401 under #606; #414, #416, #418 under #608; #408, #410, #412 defer to packaging (#141); #421, #422 merge into #1400; #424 under #1378; #426 defer; #428, #442 cut until an Integration exists |
| Upgrade and skew | #434, #436, #438, #439 | corpus tooling built; fetcher, group upgrade, Helm, job generator not | `xtask/src/compat/refusals.rs`, `compat/releases.toml:3` | defer all four to the release spec (#130), after a first tag is planned |
| Console, accessibility, visual | #1935, #2039 (and one site of #2038) | built, and leaving (ADR 0137, #1749) | `test-support/typescript/src/accessibility.ts` | cut #1935, #2039 into #1749; update #2038 |
| Docs site samples | #432, #433, #435, #437 | not built | no `docs-samples` in `xtask/src/main.rs:107-380` | defer under #605, after an SDK sample can run |
| Security and fuzzing | #429, #431 | tables, runners, replay built; probes and watch jobs not | `endpoints/runner.rs:348` | #429 defer with Plugin confinement (#813); #431 update to a local cron; create the CDP target (finding 5) |
| AI tests | #406, #407, #409, #411, #413, #415, #417, #420, #423, #425, #427 | not built; the Proving ground's Fake model exists (`proving-ground/src/model.rs`), `bench/` does not | `bench/README.md` only | defer all 11 under #602, behind #820 and #173 |
| Flaky-test and Live check machinery, hygiene | #1590, #1631, #1661, #1797, #2038, #2306, #392 | machinery built; these are its defects and proofs | `.config/nextest.toml:19` | #2306, #1797, #1631, #1661, #2038 keep and do first; #1590 update; #392 close |
| Performance checks | #440, #1575, #1576, #1733 | counted gates and rss built; no ceilings committed; time reported only | `xtask/src/targets.rs:1-10` | #440 keep (rollout step 13); #1576 defer; #1575 update (finding 6); #1733 decide now |
| Goodfetch Chromium gate | #393, #395, #397, #398, #400, #402, #404, #445 | not built | no `chromium` in `xtask/src/main.rs` | defer all 8 with Stealth (#598); #445 is an owner decision |

53 of the 72 open tickets build test tooling for something that does not exist yet (SDKs 5, install 3, MCP 5, adapters and Integrations 7, AI 11, confinement 1, upgrades 4, Chromium 8, docs samples 4, group Simulation 5); 19 concern what exists.

**Needed before a feature can be trusted:** the crash layer and the delivery model by the refactor specs #2138 and #2255 (built, minus interleavings); the Rust Journey helper by every spec's `cli` Journeys (built); the Scripted engine's Python player and the Journey wrappers by #606, #609, #610 and #611 (not built, small); the SSRF, endpoint and canary tables by #563 and #564 (built). Everything else waits for its subject.
