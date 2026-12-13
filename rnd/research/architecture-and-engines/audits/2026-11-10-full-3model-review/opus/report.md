# Goodfetch: an independent review (Opus)

Reviewer: Opus 5.5, alone, 2026-11-10. Code at `main` 456479cff; the order of work (`docs/agents/rollout-order.md`) and ADRs 0145 and 0146 read at b4c35e5d5, which differs from 456479cff by those three documents only. The tracker was read from a dump taken at 16:56 UTC, after the day's ticket corrections and triage pass (the 2026-11-10 ticket-gaps and triage logs). Nothing was built, tested or benchmarked: every figure is the project's own record, and the source of each is named. Twenty-six readers, fresh-context subagents under `notes/_rules.md`, wrote the notes in `notes/`. I read the deciding code of every finding in the top ten myself. `findings.tsv` holds all 86 findings, Appendix A marks each one against the earlier reviews (new, confirming or contradicting, with the reason), and `decisions.tsv` is the review's own decision log.

## 1. Verdict

The engine's correctness core is sound, and in places ahead of every competitor I compared it with. It has an egress gate that judges every resolved address. Leases carry epochs, and Records commit in the same transaction as their attempt, so a crash never writes one twice; no competitor has exactly-once Records. The guarded click takes 5 sequential CDP commands where Playwright takes about 13. One Operation catalog generates every surface, every failure has a typed Error code, and the tests are deterministic. That core deserves to be kept. But neither Product can be adopted today, and the plan would not show a lead even after it lands:

- **No program can use either Product.** No program in any language can hold a Page or write a crawl handler, and the order builds that surface last.
- **Foxhound is slow, but the cause is known.** It is about 12× behind Spider on the one cell measured. The cause is well diagnosed: a serial delivery chain through the file-first Run state and the Politeness transactions, plus counted work on every page. The refactor's direction (memory-first Run state, #2138) is right.
- **Collie has never been timed.** Its defaults pay costs Playwright does not: every request is paused, opening a page takes about 15 sequential set-up round trips, and live hiding runs on every page.
- **The comparison cannot prove a lead.** It reports pages over the whole process's life, on 1,000 loopback pages of 462 bytes, with the default configuration forced off.
- **Three defects make a Product unsafe or untruthful now.** The HTTP tier ignores the proxy. A model's Client can switch off the resolved-address check. The Run Verdict is a constant.
- **The planning outruns the product.** The planning documents total 9.3 MB, with 386 notes pending the owner's review and 94 tickets merged but still open. Every Quality register Exception expires on the same day, and that day every merge stops.

I would keep the engine core, the refactor's direction and most of the decisions. I would change the order: first the safety and honesty fixes, then measurement that can show a lead, then the SDK slice and the MCP server running beside the refactor instead of after it. I would defer about 150 tickets of speculative surface. I would rewrite the decision record so that each ADR states its current decision.

### The ten findings that matter most

Ranked by what each costs the owner's goal. The ids refer to `findings.tsv`.

1. **No program can use either Product, and the order builds the SDK last** (OP-01, blocker). The TypeScript SDK is 3,177 lines, its browser part 28 of them, and none of it holds a Page, Session, Locator or Crawl. Python has about 120 lines, and no MCP server exists. Thirteen refactor steps that change no operation come first. The Page tracer #1236 waits on 43 open tickets in all (3 directly), and the TypeScript Crawl tracer #1467 on 53 (6 directly). Most of those edges are not needed (OP-19, `notes/O-own-findings.md`). A TypeScript-first slice (#1236, #1237, #1467, #1359, #1363) can run beside the refactor on today's operations.
2. **Nothing in the plan can prove a lead** (OP-02 blocker, OP-29, OP-43, OP-65). `just compare`'s rate is pages divided by the whole trial's wall time (`xtask/src/compare/report.rs:177-179`, `trial.rs:750-758`). That figure mixes start-up (about 5× behind) with the steady rate (about 10× behind) on tiny loopback pages. The Foxhound arm forces `fetch.tier: http` and turns learning off (`xtask/src/compare/foxhound.rs:259,272`). No figure exists for Collie, extraction quality or a handler crawl. Only deterministic counts hold a merge (the register's 91 Enforced rows, `xtask/src/counts.rs:1085-1170`): every timed and instruction figure is informational (`GATING`, `xtask/src/perf/budget.rs:40`; `perf.rs:254-290`), the ratio against Spider blocks only once #1932 sets its ceiling, and the drift reference that would gate is not pinned. The Collie bar, "no slower than Playwright", cannot show a lead: Stagehand v4 ran 50 clicks in 945.5 ms against Playwright's 2,714.6 ms.
3. **The HTTP tier ignores the Run's proxy** (OP-03, blocker). It builds its transport with `proxy: None` (`crates/foxhound/goodfetch-fetch-tier/src/tiers.rs:912`). A crawl that sets `proxy.*` therefore sends its HTTP requests and its robots.txt reads from the machine's own address, and nothing says so. #1640 is open but sits in no step of the order. The light tier refuses a proxy (`tiers.rs:661-698`), so the HTTP tier can refuse one the same way today.
4. **The agent boundary is only a declaration** (OP-09, OP-10). The `security.*` controls carry `Authority::Every` (`crates/goodfetch-protocol/src/security.rs:29-39`, checked at `crates/goodfetch-engine/src/settings/resolve.rs:920-930`). A Recipe or a model's Client can therefore switch off `security.resolved_ip_check`, the guard against model-chosen hosts that resolve to private addresses. The person-only gate believes whatever surface the Client declares at `hello` (`crates/goodfetch-engine/src/rpc/connection.rs:918,979-987`, #1939).
5. **Foxhound's default crawl is a browser crawler** (OP-04, OP-23, OP-64). Under the default `fetch.tier: auto`, every "HTTP" request goes out from inside a browser page (`crates/foxhound/goodfetch-crawl/src/delivery/attempt.rs:886-895`). The first 3 requests of every Label on every domain are rendered a second time to compare tiers. A forced HTTP request carries no User-Agent and no browser headers (`tiers.rs:2430-2455`). The published figures measure a configuration users never get by default.
6. **Foxhound's slowness is a serial chain, and the cuts already measured have not landed** (OP-05, OP-06, OP-07, OP-45, OP-66).
   - One delivery task awaits, in turn, the Run-state writer, the Politeness actor and the analysis pool. That is why only 9 to 15 of 16 requests are in flight while no thread is busy.
   - A request keeps its HTTP admission while its document is analysed. The comment there says the opposite (`tiers.rs:1024-1053`).
   - Two measured cuts worth 27 % of the raw cell's instructions are still in the code: `CountedWork::default()` per work item (`work_items.rs:444`) and re-encoding every in-flight request at each progress update (`progress.rs:264-266`).
   - #2138 is the right fix. But its #2243 test is judged by instruction counts, a metric that cannot see the cost of a hop, and rests on the premise that Spider has no hop. Spider has the same one-hop shape (`spider-rs/spider@v2.53.9 spider/src/website.rs:1932-1939`).
7. **Collie's defaults pay for features nobody asked for, and its agent surface comes last** (OP-15, OP-16, OP-17, OP-18, OP-42, OP-47).
   - Every request of every page pauses in CDP `Fetch` (`crates/goodfetch-page/src/interception.rs:1069-1079`, pattern `*`), even with no Route and no Filter-list rule.
   - Opening a page takes about 15 sequential round trips, and live hiding rewrites style sheets on every page.
   - The Locator is a CSS string, a Page has three actions, and there is no screenshot. The tickets that close those gaps (#721 to #730) sit under #576, in no step of the order.
   - The AX snapshot, act/extract/observe and MCP have no code and come last. Playwright, agent-browser and browser-use already ship all three.
8. **Promises the code silently breaks** (OP-11, OP-08, OP-60).
   - The Run Verdict is the constant `Verdict::Verified` (`crates/goodfetch-engine/src/runs/report.rs:100`, copied at six other sites), so `--require-verified` can never fire.
   - The default crawl has no per-domain cap and no delay (`crates/goodfetch-protocol/src/foxhound/settings.rs:219-240`). ADR 0086 promises one request at a time per domain, 1 s apart.
   - Settings for unbuilt features (`wall.domains`, `paid_fetch.*`) are accepted and ignored, though ADR 0083 says nothing is ignored.
9. **The Console's removal is in no step of the order, yet every executable still embeds it** (OP-38, OP-74). Every executable still serves it (`crates/goodfetch-collie/build/console.rs:1-8`, `crates/goodfetch-engine/src/lib.rs:26`). #1749 appears nowhere in rollout-order.md at b4c35e5d5. Every refactor figure for memory, size and start-up therefore includes it, and the order's step 4 (#2255, every crate but the page crate) would rewrite about 7,000 lines that #1749 deletes. #1752 would also delete the Browser cache's format by mistake.
10. **The record is no longer a reliable source, and it is about to stop every merge** (OP-31, OP-36, OP-30, OP-39, OP-40, OP-41, OP-70).
    - All 33 Quality register Exceptions expire on 2027-01-30. `xtask register check` fails on an expired Exception and runs in every gate, the docs gate included.
    - The ADRs carry 622 "Amended by" blocks and 533 notes beside the text they replace, and "pending owner review" occurs 386 times.
    - The register's competitor figures predate the last optimization pass (22.8× instructions where the newer measurement reads 4.30×).
    - About 94 tickets are merged but open. Almost no feature ticket carries its `Existing code` list. Specs split for GitHub's body limit block each other: 236 of 450 open blocker edges cross a spec boundary.
    - rollout-order.md and the tracker disagree in four places.

## 2. The code, area by area

Commit: every code citation is at `456479cff`; `main` at `b4c35e5d5` differs by three documents only. "Verified" means I or a reader followed the claim to the deciding line; the reader is named in brackets with the note under `notes/`. Navigation: rust-analyzer (LSP) for symbol maps, references and definitions where readers used it (C1, C2, C3, C6, C7, A1); grep and file reads elsewhere, as each note says.

### 2.1 Engine core (`goodfetch-engine`: runs, run state, ledger, governor, RPC) [C1]

**Sound, plainly.** Task ownership is enforced by Clippy, not by hope: `clippy.toml:11-22` bans every spawn path and `tasks.rs:103-123`, `:204-258` are the only spawners. Zero `unwrap()` outside tests, 99 `expect("invariant: …")`. The Run's Lifecycle is one no-wildcard transition table (`runs/lifecycle.rs:28`, `:92-140`). The run-state writer is a dedicated thread committing groups with per-job savepoints, cached statements and an epoch fence (`run_state.rs:600-656`, `:1396-1493`, `:1414-1432`). The Usage ledger never under-charges after a crash (`runs/slices.rs:150-205`). Governor shares are fair and never held across `.await` (`governor/shares.rs:169-295`). Framing is bounded before parse (`rpc/framing.rs:15-19`, `:62-86`). This is a well-built core.

**Not sound.**
- **The Runs' registry is one actor whose loop awaits disk** for starts, resumes, progress messages (a run-file commit then a Run index write that opens a new SQLite connection and fsyncs), `uses`, ended Runs' reports and the machine-ID file (`runs.rs:4104-4108`, `:5198-5236`; `run_index.rs:133-162`). Every Run's control calls, Key-value writes, Session lookups and the Daemon's `/livez` and `/readyz` (`ops.rs:94-95`) queue behind one Run's I/O. Spec #2255's #2258 frees only start and resume. *Change:* every disk await leaves the loop; health probes read a published snapshot.
- **At 256 calls in flight the RPC server stops reading everything** (`rpc/connection.rs:662-676`), including the replies to the engine's own handler requests, `$/cancel` and `$/credit`: calls waiting on a handler's reply can hang until their deadline. A crawl serving many handlers reaches 256. *Change:* replies and control notifications bypass the in-flight cap. No ticket names it.
- **Two dedicated OS threads per live Run** (writer `run_state.rs:600`, WAL checkpointer `wal_checkpointer.rs:66`), Collie Runs included: a Daemon with 200 idle Collie Runs holds 400 threads.
- **ADR 0142 (memory-first Run state) is entirely unbuilt:** no `batch` level, no `run_state.batch.*` key exists in the catalog.
- **A stop copies and SHA-256-hashes the whole run file** (`runs.rs:5421-5427`), so a pause of a large crawl costs a full file copy.
- **The governor reads only the engine's CPU**, not its browsers' (`governor/system/linux.rs:213-228`), so a browser-heavy Run is sized blind.
- **The Run Verdict is a constant.** `runs/report.rs:100` sets `verdict: Verdict::Verified` and every other site copies it (`runs.rs:5115`, `:6323`, `:6338`; `runs/reindex.rs:142`; `runs/takeover.rs:116`, `:140`) [verified myself, from A1]. A Run that ought to be rejected reports `verified`, and `--require-verified` (exit code 21) can never fire. That is a false statement in the Run report, worse than a missing feature.
- `runs.rs` is 6,576 lines under a two-line `Size:` reason (A7-05).

### 2.2 Safety: egress, secrets, tokens, robots, CLI [C2, A2]

**Sound, plainly, and ahead of the field.** One Gate judges the URL, the lookup and every answer, and the connection uses only the judged addresses (`egress/gate.rs:159-190`, `http_client.rs:344-410`, relay `egress_relay/serve.rs:316-341`), so DNS rebinding cannot slip between check and connect. IPv4-mapped, NAT64, 6to4 and Teredo forms are decoded (`egress/address.rs:118-150`); metadata addresses need an exact entry (`egress.rs:435-443`). Every browser Session is forced through a per-Session relay with `<-loopback>` (`driver.rs:789-806`) and WebRTC held to proxied UDP. Spider checks only literal IPs on redirects (`spider-rs/spider@v2.53.9 spider/src/website.rs:2834`). Tokens are 256-bit, compared in constant time everywhere (`endpoint.rs:58-60`), stored 0600. Secrets are masked in three scopes and `xtask mask-writers` checks every writer. robots.txt follows RFC 9309 with a ReDoS-free matcher (`robots_txt.rs:827-855`). Stdout discipline holds (grep finds only the three allowed writers). Every `unsafe` block's SAFETY comment holds.

**Not sound.**
- **Blocker: Foxhound's HTTP tier ignores the Run's proxy.** `fetch-tier/src/tiers.rs:912` builds the transport with `proxy: None`; a crawl that sets `proxy.*` sends its HTTP-tier requests and robots.txt reads from the machine's own address. The light-browser tier is refused beside a proxy for exactly this leak (`tiers.rs:661-698`); the HTTP tier is not [verified myself, from A2]. #1640 fixes it; nothing refuses the combination meanwhile.
- **A Recipe or a model client can switch off the resolved-address check.** `goodfetch-protocol/src/security.rs:29-39` gives every `security.*` control `Authority::Every`; `resolve.rs:920-930` accepts it [verified myself, from C2]. With it off, a host a model chose that resolves to 169.254.169.254 passes. The narrower `egress.private_ranges` is refused to both. Only `security.browser_sandbox` is raised to `Configuration`.
- **Secret placeholders bound to domains are not built**: the check exists (`secrets.rs:725`) and no Product path calls it with a binding (#654–#656). The binding's own domain match accepts a public suffix (C2-05).
- **Every browser launch re-hashes the whole pinned build** (~400 MB, ~300 files) before it starts (C2-02); Playwright trusts a marker.
- **Politeness costs two cross-process SQLite write transactions per request**, and a refused take probes every other holder's run folder inside the write lock (C2-03); ADR 0053's own contract is 2 transactions and 0 prepares, the register reads 6.9 and 33 (`TESTING.md:1434-1435`, A3-02).
- The CLI prints page text raw to a terminal (escape injection, C2-06); `sample.echo` and `sample.crawl` scaffolding still ship in both catalogs (C2-07); the engine's own HTTP client reuses no connection (C2-09); the mimalloc purge delay of 0 is unmeasured and not a setting (C2-11).

### 2.3 Collie's page and CDP crates (`goodfetch-page`, `goodfetch-cdp`) [C3]

**Sound, plainly.** CDP over two pipes on fds 3/4, no port (`launch/pipe.rs:33-68`); zero-copy NUL framing (`goodfetch-cdp/src/framing.rs:133-144`); every buffer bounded (`connection.rs:36`, `:41`); `Runtime` never enabled by the engine and every engine script in an isolated world (`driver/world.rs:12-36`). **The guard is the checked click with the fewest round trips in the field:** one `callFunctionOn` checks and arms, long-polling up to 1 s (`guard.rs:62`), stability waited for only while an animation runs; a click on a known document is 5 sequential CDP commands, against about 8–13 for Playwright 1.65 (`microsoft/playwright@v1.65.0 packages/playwright-core/src/server/dom.ts:400-525`) [C3, K2]. Spec #2256's every `Existing code` line holds (C3 checked 19 citations; "44 files name CDP" reproduces).

**Not sound.**
- **Every request of every page pauses in CDP `Fetch` on the default path.** `interception.rs:1069-1076` enables `Fetch` with `url_pattern: "*"` at the request stage, "every request before it leaves" (`:1079`) [verified myself, from C3]. Each subresource is one browser→engine→browser round trip even with no Route and no Filter-list hit, while the relay already enforces egress at the network layer. The off state is not free. #1895 plans credentials without patterns on a premise nobody has proven.
- **Opening a page is about 15 sequential round trips** where Playwright sends its set-up at once; the register counts commands, not the critical path, so no row would see a fix (C3-03).
- **One connection task fans every event to every subscription under one mutex**, and each of a page's ~10 readers deserializes the same event again (C3-04).
- **Live hiding is on by default** and costs every page `DOM.enable`, `CSS.enable` and three sheet rewrites per document and frame (C3-05).
- **Every CDP command awaits an always-on log actor** whose writer reopens its file per batch (C3-07; #1891).
- **A page whose follower falls 4,096 events behind is reported destroyed or its browser crashed**, which crashes its Session and charges a crash in Usage (`driver/ending.rs:70,81,91`).
- **Completeness:** locators are CSS only on the wire (`goodfetch-protocol/src/page.rs:694-701`, `{page_id, selector}`), three actions (click, fill, press), main frame only, open shadow roots only, no screenshot (C3-02, A4-02, A7-06).

### 2.4 Foxhound's crawl (`goodfetch-crawl`, `-frontier`, `-session-pool`, `-dataset`, `-sql-tab`) [C4]

**Sound, plainly.** Leases with epochs fence late commits inside the outcome's own job (`lease.rs:274-276`); Records, staged admissions and Key-value writes commit in the same job as the work item's end (`lease.rs:257-310`, `dataset/src/records.rs:97-140`): exactly-once Records in the run file, which no competitor offers. Resume counts in-flight attempts as `handler_lost` (`delivery.rs:556-586`). URL identity follows ADR 0120 (WHATWG, only safe fixes). Domains take turns round-robin with bounded queues (`frontier/src/queues.rs:44-46`). Spec #2138 describes the code accurately (C4 checked 11 of 11 citations).

**Not sound.**
- **The performance design is the opposite of Spider's.** One delivery task admits, takes Permits, writes leases, settles and writes outcomes in turn; every link is admitted by SQL on the run-state writer thread; the Frontier's interface is a SQLite connection throughout; the per-domain queues scan every key several times a page (C4-02, C4-04, C4-05). Measured: 1.99 M instructions and 61 system calls a page against Spider's 0.40 M and 12; 9–15 of 16 requests in flight at 1.1–1.7 cores; three single-threaded hops with 33 futex calls a page against 5.5 (`rnd/research/performance-and-benchmarks/2026-11-06-spider-gap.md` §2, at `origin/spec/1577` cc72b0f93, not `main`).
- **Two of the cheapest wins are still in the code:** a default `CountedWork` built and dropped per links batch (`work_items.rs:444`, 18 % of raw's instructions, #2133) and in-flight progress serialized to JSON on every change (`progress.rs:264-266`, 9 %, #2134) [verified myself].
- **Under the default `fetch.tier: auto` the "HTTP tier" sends from inside a browser page**: `delivery/attempt.rs:886-895` routes every hop through `tiers.in_browser(...)` unless a tier is forced [verified myself, from C5/C4]. With the first 3 requests of every Label on every domain also rendered in the full browser (A1-06, A5-03), a default crawl is a browser crawler. Every `just compare` cell forces `fetch.tier: http` and `frontier.learning: false` (`xtask/src/compare/foxhound.rs:259-272`), so no figure measures what a user gets by default.
- **The default crawl has no per-domain cap or delay**: `politeness.domain.concurrency` and `.delay` default to null (`goodfetch-protocol/src/foxhound/settings.rs:219-240`) against ADR 0086's title "one request at a time per domain by default" [verified myself, from A5]; #1499 fixes it, late.
- **A failed outcome write can leave a work item `leased` for good and the Run still finish complete** (C4-08, read end to end, not triggered; medium confidence).
- The body is copied 2–4 times between socket and tree, once under a global `Mutex<Pages>` (`fetch-tier/src/tiers.rs:1995`, C5-06); the register's X3 records 234.45 bytes allocated per body byte against ADR 0134's ceiling of 2 (`TESTING.md:1515`), and no open ticket owns closing it.
- The Session pool is bookkeeping: its proxy-tier ladder climbs (`session-pool/src/pool.rs:363-367`) and nothing maps a tier to a proxy (K1-07); a Challenge met in the browser ends `blocked` (`escalation.rs:13-15`).

### 2.5 Fetch tiers and extraction (`goodfetch-fetch-tier`, `goodfetch-extractor`, `goodfetch-clean-up-rules`) [C5]

**Sound, plainly.** Redirects follow the Fetch standard (`redirects.rs`), sniffing ports Chromium's mime sniffer, the charset prescan follows the HTML standard, body limits, cut-body detection and decompression-bomb bounds hold (`driver.rs:705-855`, `decoding.rs:116-130`), egress is judged per hop and per DNS answer (`transports.rs:870-956`). Counted work is a relaxed atomic add, light enough to stay on in release builds. The vendored forks are small and each has its reason.

**Not sound.**
- **"Parsed once" holds only in the benchmark's settings.** With learning on and a format asked, the common case, a page is parsed twice, read by Readability twice with up to four whole-tree clones, copied into an rcdom tree for Markdown and lowercased whole for block classification (C5-03, C5-05, C5-08, `main_content.rs:65`). B1 has no cell that asks a format.
- **Cosmetic clean-up rebuilds its rule lists per page and tests every element against every rule** (`removal.rs:143`; 58 % of the extraction cell's instructions, spider-gap note). Spec #2164 targets it and misses `removal.rs:299`.
- **A forced `standard` HTTP request sends no User-Agent, no browser headers and no cookies** over a rustls/hyper fingerprint (`tiers.rs:2430-2455`), against ADR 0021's "real browser identity"; no ticket.
- The light-browser tier starts one Lightpanda process per request, with no proxy and no cookies (C5-11). Two DNS caches per transport (C5-09). Two html5ever versions linked (C5-13).

### 2.6 Protocol, codegen and SDKs (`goodfetch-protocol`, `xtask codegen`, `sdks/`) [C6]

**Sound, plainly.** One Rust catalog declares 110 operations (86 Collie, 24 Foxhound), 29 events, 109 Error codes and 208 settings with class, kind, reach, stability and version (`catalog.rs:300-327`); the engine dispatches only catalog operations (`composition.rs:308-345`, `rpc/connection.rs:978-1016`); the CLI builds its commands from it at run time (`catalog_commands.rs:452-473`). Framing is hardened, flow-controlled by credits, versioned on both ends, and measured at ~19.5k instructions per small message. JSON-RPC to an engine beside the browser is the right wire (ADR 0024's measurements; Stagehand v4 chose the same split, K2).

**Not sound.**
- **Blocker: no program in any language can hold a Page, Session, Locator or Crawl.** TypeScript connects, starts and finishes a Run and uses its Key-value store (`sdks/typescript/collie/src/collie.ts:58-96`, `collie-client/src/run.ts:27-80`); `browser.ts` is 28 lines. Python has generated types and no runtime; Rust has no SDK (`crates/goodfetch-collie/src/lib.rs:27-28` exports the composition only). No MCP server, no Framework adapter, no Integration (one-line READMEs) [verified myself]. The hand-written SDK code is ~1.5k lines against ~98k in `xtask`.
- **The generator ignores each operation's kind and class**: it emits one flat class of snake_case methods (`pageGoto(params)`), not ADR 0099's per-object API; the public TS `RunReport` already mixes casings (C6-02).
- **Python results use pydantic's `model_construct`**, which leaves nested models as dicts: `report.error.code` raises `AttributeError` (C6-03; from the library's documented behaviour, not run).
- **Nothing lets an SDK answer `page.url()` without a round trip** (no pushed navigation state, C6-05); the Locator's wire form is a CSS placeholder that no ticket replaces (C6-04).
- **A Rust program serializes every call to JSON even to its own linked engine** (`goodfetch-engine/src/transport.rs:52`), and since ADR 0104 its own handlers and Hooks go the same way (A1-01). Four Rust JSON-RPC client stacks exist and #1221 plans a fifth (C6-06).
- **Every `ctx.push` and every Hook of an SDK handler is one round trip to the program**, and no Cost contract counts it (A6-03); `just compare` measures only the code-free crawl, so this per-page cost is unmeasured (K1-02).

### 2.7 Tests, gates and tooling (`xtask`, `ci/`, `goodfetch-test-support`, `proving-ground/`) [C7, A3, A7]

**Sound, plainly.** Determinism is enforced by `disallowed-methods` (`clippy.toml:39-53`); no retries in any runner (`.config/nextest.toml:19-44`); a crash VFS used at 39 sites in 18 files; model-based tests with proptest state machines; a Proving ground with an oracle independent of the tools and network profiles `rtt-0/20/100/300`. `just compare` is honest in mechanics: interleaved seeded trials, fresh processes, server-side observation, a same-work check.

**Not sound.**
- **`just compare`'s pages/s is whole-process wall time over a toy site.** `xtask/src/compare/report.rs:177-179` divides pages by `measured.seconds`, which `trial.rs:750-758` takes around the whole crawl process [verified myself]. The raw cell is 1,000 pages of ~462 B on loopback, so Spider's 11,766 pages/s is ~85 ms of process life, start-up included. The marginal slope still shows ~10× (0.46–0.79 ms against 0.04–0.06 ms a page) and first-request time ~5×; both gaps are real, one figure conflates them, and neither resembles a real site.
- **Nothing measures Collie, and `bench/` is empty**: "the built engine has never been timed" (#2282's own body).
- **No timed or instruction figure holds a merge.** The 91 Enforced rows of the register gate on deterministic counts (`xtask/src/counts.rs:1085-1170`, an `over-limit` finding fails), but every perf-budget figure and ceiling is only noted while `GATING = Informational` (`xtask/src/perf/budget.rs:40`, `xtask/src/perf.rs:254-290`); the ratio against Spider blocks only once #1932 sets its ceiling (`TESTING.md:1477`); and the drift reference, which gates whatever `GATING` says, has no pinned build (`TESTING.md:1478`). The full gate's `perf` step (27–58 min of a 41–61 min gate) mostly builds base and head for that informational comparison (C7-03).
- **All 33 Quality register Exceptions expire on 2027-01-30, and an expired one fails `xtask register check`, which runs in every gate including the docs gate** (`TESTING.md:1572-1574`, `:609`) [verified myself, from A8].
- **The register's competitor figures are a pass out of date**: `foxhound.spider_instruction_ratio` 22.799 at f7aaaf802 and 329 system calls a page (`TESTING.md:1477`, `:1503`), against 4.30× and 61 measured after #1577's pass. Three of my readers quoted the stale figures.
- **No fuzzing runs anywhere** (19 targets; `cargo fuzz check` only compiles them, `justfile:1349-1351` "no fuzzing runs"; their committed seeds and crashers are replayed as unit tests in the Quick suite, which is not mutation; two target the removed Console) (A7-02). **The Release suite has never passed a cell** (4 runs, 0 successes), so no macOS, Windows, arm64 or musl build has been tested (C7-05, A6-04). ADR 0135's VM and Mac runner do not exist (A7-01).
- **About 20k lines of incremental-gate machinery** now serve one full gate per spec; about 7k lines serve disabled workflows; `quarantine.toml` is empty while 5 `flaky-test` issues are open (C7-06–C7-08). `TESTING.md` is 91,590 words and contradicts itself (C7-09, C7-10).

### 2.8 What is still in the Products that should not be

- **The Console still ships in every executable** (`crates/goodfetch-collie/build/console.rs:1-8`, "no executable ships without its Console"; `goodfetch-engine/src/lib.rs:26` `pub mod console;`; 1,044 lines of `console.rs`, `content_origin.rs`, `people.rs`), and #1749 is in no step of the order [verified myself, from A8, C1, A1]. Every refactor measurement of memory, size and start-up runs with it.
- **V8 adds 42.8 MB to every executable** even when no script runs (A2-08).
- Settings for unbuilt features are accepted and silently ignored (`wall.domains`, `paid_fetch.*`), against ADR 0083's "nothing is ignored" (A2-02).

## 3. Specs and tickets

Tracker dump at 16:56 UTC (1,439 open issues, none `needs-triage`). Spec-to-ticket links come from `subs.json`, and blocker edges from native dependencies read with `gh api` (read-only). The detail behind each verdict is in the reader notes named in brackets.

### 3.1 The refactor campaign

| Spec | Verdict | What to change (issue numbers) | Serves the goal? |
|---|---|---|---|
| **#2212** Comparison arms [T1b] | **keep #2213 first; change the arm tickets; reorder** | #2213 is sound. The five arm tickets #2214 to #2218 are stubs of about 1 KB: give each the work it does per cell, its concurrency and its robots/delay mapping. Extend the same-work check, which today checks the request side only (`same_work.rs:1-13`), to the output. Land OpenSpider (#2216) and pagesift before #2176, since under the owner's "best competitor" rule they can set the bar. The durable bar names Crawlee, whose durable cell is `NotSupported` in code (`matrix.rs:325-339`): read it against the best of OpenSpider, Scrapy 2.20 and Crawlee. Add the cells from section 5 (start-up and steady rate apart, realistic pages, the default configuration, a handler crawl). | Yes: it is the instrument, and without these cells it cannot prove a lead |
| **#2138** Memory-first Run state [T1b] | **keep the design; change five tickets** | #2243: fix the premise (Spider has the same hop) and judge it by requests in flight and the steady rate, not instruction counts. #2168: add the rule that keeps the duplicate check exact between #2168 and #2169. #2169: re-derive its 95 B per URL from real URL identities, and add a time-per-admitted-link row at 1M and 10M URLs (OP-80). #2176: make #2201 and #2188 its blockers, since today it reads a target known to be missed (858k against 487k instructions). State what an acknowledgement of `run.add_seeds` and `run.retry_failed` promises at each Durability level (OP-46). | Yes: necessary, not sufficient |
| **#1838** Spider-gap cuts [T1a] | **split in three** | (a) The step-2 raw cuts as filed: #2133, #2134, #1896, #1888 with #2135 merged into it. (b) A Collie CDP spec run right after #2256 and judged on Collie's compare cell: #1891, #1892, #1893, #1894, #2071, #1898, plus the "pauses nothing" half of #1895. (c) The engine-services hygiene remainder: #1885, #1886, #1887, #1889, #1890, #1897, #1934, #2132, #2289, with #2069 merged into #2245. Land #2066 and #2106 from `spec/1838` now and delete the branch. Split #1899 so that its robots.txt half blocks #2172 (OP-67). Create tickets for the per-page Page-check compile and for the public uncounted `UrlPattern` compilers (OP-68). | Yes for (a) and (b); (c) is hygiene |
| **#1577** First Spider-gap pass [T1a] | **keep; change #1931, #1932, #1933** | Built and merged (#2074). #1931's first criterion cannot pass, because X1 and X4 stay by decision and nothing closes X3. #1931 and #1932 still ask for "`full` against `fast`", though ADR 0142 made batch the default. Rewrite all three against the 2026-11-10 grilling: the default row, the fastest competitor, the steady rate. Pin the drift reference at #2281's base run, not at step 13. | Yes, as the campaign's close |
| **#2255** Runs' registry [T2a] | **keep; change** | Widen #2258 to every disk await of the registry loop, `StoredKey` first (OP-13, OP-49). State and count the gain from no longer cloning a `Run` (at least five heap allocations, at about 90 sites). Answer #2299. #2259 can merge with #2261. | Indirectly: control-call latency, and fewer allocations per unit |
| **#2256** Page owners and one reader [T2a] | **change; reorder; cut a part** | Take Collie's first timing (#2282) now. Build the click burst (#2270) and the connection's encode-once before the 28 behaviour-neutral tickets. Decide in the spec how a call finds its Page's owner. Count spawns per read and action, and time the round trip to the owner. Bound what the single reader does inline (one task, one 4,096-event buffer, OP-19). Complete #2265's reader list and #2276's scope. Merge #2277 into #2182. Move the "one module names CDP" boundary to #739, where a second implementation will exist. | Yes, once the per-action cuts lead |
| **#2139** Browser crawl [T2b] | **change** | Add a bar on CPU per page (795 against 164 CPU-seconds per 1,000 pages is the measured cause) and Crawlee's arm. Split #2182. Measure Collie after #2179 and #2200, which change its defaults. | Yes |
| **#2164** Extraction [T2b] | **change** | #2188 must drop the `*` selector, and its acceptance needs an instruction figure for the streaming pass (OP-69). #2164 also misses the per-page cost of clean-up rule removal (OP-22). Move #2288 out. Settle the bar's text against the owner's "best competitor" rule. | Yes |
| **#2165** Executable size and memory [T2b] | **change; reorder** | Move #2201's shipped-target (musl) comparison before #2281's base run (OP-34). Train the profile-guided build #2203 on every scenario and land it last, before #1931 (OP-51). Split #2200. Load V8 and other heavy capabilities lazily, and count fixed resident memory per capability (OP-63). | Yes |
| **#2194** Fair admission [T2b] | **keep with changes** | Split the held-admission defect out of #2195 into its own ticket at step 2 (OP-06). | Yes: fairness and safety |

The order's statements and the tracker disagree in four places, and two file-level overlaps (#2178 with #2260; #2187 and #2189 with #2261, #2243 and #2246) are held by neither (OP-70). Fix this by making the tracker the order and checking rollout-order.md against it.

### 3.2 Feature specs

**Infrastructure** [T3]
- **#130 Repository, CI and release: split.** "Gate and repository" now (#1719, #2040, #1726); "first publish" (#138 to #150, #202 to #210, #320, #1534) deferred until a publish is near. Fuzzing should not wait for #320's App and runner (OP-32).
- **#152 Proving ground: change.** Share one statistics module with `just compare`, and add a verdict rule (OP-65). Add extraction quality now. Move the fixtures (#328, #1535, #1537, #1539, #1540) into the specs that consume them.
- **#213 Engine runtime: split and change.** Daemon groups and Partitioned crawls form one spec; the Script sandbox another. Detach #1577. Close the 21 merged-but-open tickets, with their remaining parts filed as tickets (OP-39). Gather the Daemon-group tickets from other specs here: #670 to #672, #821, #1111, #1116.
- **#325: change. #326: cut as a spec, and merge each harness into the surface spec it tests. #327: split by consumer** (Chromium, AI, upgrade). Keep #440, #1733, #1797, #2038 and #392 now (OP-54).

**Security, site access and collection** [T4]
- **#563 + #564 Security, Collie: merge into one run; change.** Keep the remaining parts of the built security core, the Secret placeholders #654 to #659 (unbuilt today, OP-58) and the raw-CDP and Lent-page safety (#660 to #662). Move the Exposed Daemon tickets (#667 to #672, #674) next to #1937 and #213. Fold #668 into #1125 and #669 into #1151, which build the same thing two ways (OP-72). Cut #733.
- **#565 Security, Foxhound: keep; reorder** after #581, #582 and the plugin spec #597, since 17 of its 21 tickets judge Sinks, Hooks and Fetch backends that do not exist yet. Fix #684's internal contradiction.
- **#576 + #577 + #578 + #594 Site access, Collie: merge and split by purpose.** Page API parity comes first among the features: #721 to #730, #739, #1607, #2293, plus the structured Locator decision (OP-76). Then Sessions and logins (#732, #734 to #748), lending (#749 to #752), the Browser host (#753 to #756), and Walls/GPC (#712, #757, #758). Close #594, cut #1677 (a Console test), cut #733.
- **#579 Site access, Foxhound: change.** Block the hot-path tickets on the campaign: #1630, #1632, #1636 to #1639, #1653, #1657, #1783, #1621, #1627 (OP-71). Move #1730 into the campaign. Cut #1596. Turn #779 to #781 (x402) into a Plugin (OP-73). Pull #1640 (the proxy) to the front.
- **#580 Collection, Collie: keep.** Add the PDF and DOCX ticket (OP-55), and drop the criterion #729 duplicates from #804. The Response cache (#793 to #798) and recordings (#799 to #802) come before #582's WARC.
- **#581 + #582 Collection, Foxhound: merge what remains; split the Sinks** (#1121 to #1204) into their own spec, core Sinks and the Airbyte/Singer bridge first. #984's alphabetical-columns residual has no ticket: file one.

**Operations, plugins, stealth and AI** [T5]
- **#583 and #584 Ops: change and reorder.** The single-node path first. Rewrite the tickets bound to the Console (#1334, #1312, #1290, #1288) and #1268.
- **#586 and #587 Cloud-readiness: cut most and defer.** Keep the five engine-side contracts (#1374, #1377, #1402, #1426, #1429) and a slim #1383. Close #1370, which is merged on `main`. Cut #1420 and #1457.
- **#588 + #589 Scheduling, Collie: merge the parts; change.** Drop the Console variants and the Stub gateway's scheduler. **#590: keep** (change tracking against a Baseline).
- **#595 + #596 Plugin protocol, Collie: merge, then split in three.** SDK handlers and kind drivers first, a Linux process host second, the signed index and OCI distribution once plugin authors exist. Merge #814 into #823. **#597: keep; reorder.**
- **#598 + #599 Stealth, Collie: merge; change.** Add a ticket refusing `Runtime.enable` under stealth unless a setting allows it. Decide #445 (the Goodfetch Chromium) before #925 (OP-57). Close or narrow #849, #857 and #882. **#600: keep, and pull #1640 now.**
- **#601 + #602 AI, Collie: merge; move to the front of the feature steps** with the foundation chain #824 to #870 first (OP-42). Settle the #824/#1333 duplicate. Rewrite #1050 against #1957. **#603: keep;** update #1127, which #1717 partly supersedes.

**Client surfaces (area 11, #604 to #611)** [T6a]
These eight issues are sections of one document cut for GitHub's body limit, not units of work. A run of #608 would build Zapier and nine Notification channels beside the MCP server.
- **Re-cut them into about 15 deliverable specs** (OP-41). First a TypeScript-first slice: #1231, #1233, #1253, #1257, #1218, #1236, #1237, #1310, #1359, #1360, #1363, #1464, #1467, #1468, #1473.
- After the slice: the SDK core (#1225 to #1280); the Rust SDK with the decision on a handler path with no hop (#1221, #1223, OP-27); page breadth, Sessions and secrets, the testing kit, AI and lending as separate specs; MCP breadth and skills.
- Adapters, Integrations and the HTTP listener, Notifications and `init` wait, each as its own spec.
- Move each Journey ticket of #609 and #610 into the spec it proves. Move the docs tickets of #605 (#1433 to #1440, #1428, #1430, #1431) to the end, since they document an API not yet built.
- Write each spec's `Existing code` list when it enters the order (OP-40): the area-11 tickets describe a codebase 5,333 commits old.

**Other specs** [T6b]

| Spec | Verdict |
|---|---|
| #1749 Console out | **reorder and change:** run it right after #2281, before the order's steps 3 and 4 (OP-38). Strike the Browser cache from #1752 (OP-74) and name the Kennel. |
| #1836 Continuous crawl | **keep; change:** rewrite its storage against ADR 0142, add a change set per Record (OP-56), and do WebSub last. |
| #1937 A person acts through a Client | **split into five:** the person's answers through the CLI (with #1939, early), the Live view, the Run trace with #1055 first, accounts deferred, orphans sent home (OP-86). |
| #1943 Client relay, #1995 CRDT working copies, #2006 Building conversation | **defer** out of the campaign and the first feature steps (OP-53). |
| #1957 Attended Sessions | **merge** into the Live view spec's tail. |
| #1969 Crawl drafted from a prompt | **keep:** it checks the model's choice where Firecrawl's equivalent does not. |
| #1978 Evaluations for the building conversation | **split:** keep 14 tickets; #1987, #1988 and #1992 wait with #2006. |
| #2023 Host gate | **defer;** if kept, only the composition trait, after the refactor. |

### 3.3 Corrections across the tracker

1. **Close the tickets already merged on `main`** (about 94 in T5's specs, 51 in T4's, 26 in T3's, overlapping). File each remaining part as a ticket of its own, then retire the archived `partial.txt`. #1370 is the clearest case: `main` carries `c12fdd838 chore: merge #1370 …` while the issue is open.
2. **Feature tickets that edit code the refactor rewrites need an edge to it** (50 feature tickets are frontier-ready today, OP-71). Block every ticket that touches `goodfetch-page` on #2279, and every one that touches crawl delivery on #2167. Re-read #1695, whose premise (`with_markup`) is gone.
3. **Merge the specs split for body size** (#576/#577/#578/#594, #563/#564, #581/#582, #588/#589, #595/#596, #598/#599, #601/#602). Where GitHub's limit binds, keep the body in a file in the repository.
4. **Cut the duplicates:** #733 (repeats #655 to #657), #1596 (repeats #775), #729's first criterion (repeats #804's), and the pool-per-Label rule stated in four tickets (#689, #773, #1081, #1615), which should live in #773 only.
5. **Sweep the open tickets for the Console** (about 20 still build or test it) and for ADR amendments with no back-reference (OP-37).

## 4. The plan: the order I would build in, and why

The order today (rollout-order.md at b4c35e5d5) runs fourteen steps: thirteen refactor steps, then every feature in one step with no order inside it. The refactor's content is mostly right (section 3.1). Its place is not. It sits ahead of the only things that let a user adopt a Product or let anyone see a lead, and its own acceptance figures are read on an instrument that cannot show one. My order rests on three rules:

1. **Safety and truth first.** Nothing ships that leaks an address, lets a model lower a guard, or reports what it did not check.
2. **Measure before cutting.** Every cut is judged on a figure that can show a lead, taken on the shipped executable, in the configuration a user gets by default.
3. **Let a user in early.** The SDK slice and the agent surface run beside the refactor on today's operations. The refactor changes no operation, so nothing built in the slice is undone.

| Step | What | Why here |
|---|---|---|
| **0. Safety and honesty fixes** | Refuse a proxy with the HTTP tier, or honour it (#1640, OP-03). Give the `security.*` controls `NotByRecipeOrModel` authority (OP-09). Make the person-only gate depend on how the Connection was authenticated, not on what it declares (#1939, OP-10). Compute the Verdict (OP-11). Set ADR 0086's Politeness default (#1499, OP-08). Fix the protocol server's stall at 256 calls (OP-12). Refuse unbuilt settings (OP-60). Give each Exception its own expiry date (OP-31). | These make a Product unsafe or untruthful today. None depends on another, and none touches the files the refactor rewrites, except #1499, which the default-configuration cell needs anyway. |
| **1. An instrument that can show a lead** | #2213. Fix the comparison's metric: start-up and steady rate as two figures (`report.rs:177-179`). Add the cells for realistic pages, the default configuration, handler crawls and 1M URLs, with a verdict rule (OP-02, OP-65). Build the shipped (musl) executable in the comparison (#2201's compare part, OP-34). Add Collie's first timing (#2282) with Stagehand v4 and Puppeteer arms (OP-43). Refresh the register's figures and pin the drift reference at #2281's base run (OP-30). | Every later step is judged here. Taking the base after the cuts would hide what they did. |
| **2. The measured per-page cuts** | #2133, #2134, #2135 merged into #1888, #1896. Release the held admission during analysis (split from #2195, OP-06). Fix #2188's `*` selector (OP-69). Split #1899 so that robots.txt is parsed once per origin (OP-67). Build the Page check's matchers when the Run starts (OP-68). | Each removes counted work already measured on the raw cell, independent of the Run state rebuild. Together they are about a third of the raw cell's instructions. |
| **3. The Console leaves** | #1749, with #1752 corrected (OP-38, OP-74). | Before any figure on memory, size or start-up is taken as a bar, and before the order's step 4 (#2255), which edits every crate but the page crate, would rewrite the 7,000 lines it removes. |
| **4. Memory-first Run state** | #2138 with the five changes in section 3.1, judged by requests in flight and the steady rate. Then #2172 (Politeness from memory, OP-66). | The structural cause of the raw gap. It is right now because the instrument (step 1) and the per-page cuts (step 2) separate its gain from theirs. |
| **5. In parallel with 2 to 4: the user's first program** | The TypeScript-first slice: a Page, a Locator and a Crawl with handlers, over today's operations (#1231, #1233, #1236, #1237, #1310, #1464, #1467, #1468). The MCP server with a current page and an AX snapshot (#1359, #1360, #1363, #824, #1333). Decide the structured Locator and the per-Page state stream before #1236 (OP-76). Cut the roughly 15 edges that hold the tracers behind unrelated engine tickets (OP-19). | Neither Product can be adopted without it. Building it now also gives the handler crawl (cell 4 of section 5) something to measure, so the refactor's figures describe framework use. |
| **6. Collie's per-action cost, then its structure** | The click burst (#2270) and encode-once. On 2026-11-10 the owner placed the burst inside the rework; I would take it first, since sending three input events as one burst changes no Page's state (`crates/goodfetch-page/src/driver.rs:1120-1127`). Pause only what a Route, a Filter list or the navigation gate needs (#1895's half, OP-15). Hide live only while someone watches (OP-17). Send the page set-up commands together once #2282 shows what their sequential wait costs (OP-16). The owner deferred this to #2183's measurement on 2026-11-10; #2282 reads the same wait earlier. Then #2255, then #2256 with the changes in section 3.1 and the CDP boundary deferred to #739. Then #1838's Collie CDP part as one run. | Collie's measured per-action costs come before the 28 behaviour-neutral owner tickets, so the owners are judged against a faster baseline and their own latency shows. |
| **7. The default fetch tier** | Decision D3 (section 6): an HTTP client with the Session's browser identity under `auto`, and tier evidence per Label across domains. Then #2294 and #2139 with a CPU bar. | The comparison's default-configuration cell (step 1) shows how far the default is from the published figures. Only an owner's decision closes that gap, and #2139 depends on it. |
| **8. The rest of the campaign** | #2164 (with #2188 fixed), #2194, #2139, then #2165 with the profile-guided build trained on every scenario and landed last (OP-51). | Each is judged on the instrument with the earlier cuts in the base. The profile-guided build last, so it does not make the other specs' untrained paths cold. |
| **9. Close #1577** | #1931, #1932 and #1933 rewritten against ADR 0142 and the 2026-11-10 grilling (OP-52). | Closes the campaign on criteria it can pass. |
| **10. Features, in dependency order** | First Collie's page parity (#721 to #730, #739, #1607, #2293: Locator algebra, frames, screenshots) and the AI foundation (#824 to #870). Then the SDK core and the Rust SDK with an in-process handler path (OP-27). Then the PDF and DOCX formats (OP-55), the Response cache and recordings, Secret placeholders before any AI action types a secret (OP-58), continuous crawl rewritten for ADR 0142 (OP-56), and the Goodfetch Chromium, Linux first (OP-57). The Sinks follow: core Sinks and the bridge first. After them come the plugin handlers and kinds, scheduling, ops, the Live view and the Run trace. Deferred until users or a cloud exist: Cloud-readiness beyond its engine contracts, the Client relay, CRDT working copies, the Building conversation, the Host gate, x402 payment, the plugin ecosystem, and first-publish machinery until a publish is near. | Parity and the agent surface decide adoption against Playwright, Stagehand and browser-use (section 5.2). The deferred items serve no user who exists, and they already add counters and contracts to the paths the refactor rebuilds. |

Alongside every step, without blocking any:
- Rewrite the decision record to its current state (decision D6).
- Close the merged-but-open tickets and write the `Existing code` lists when a spec enters the order (section 3.3).
- Run fuzzing nightly on the rented server (OP-32).
- Make the tracker the one place the order is written (OP-70).

## 5. Features and performance against each competitor

Sources: the pinned clones in `/mnt/HC_Volume_107255002/review-clones/` (`_manifest.tsv`), cited `repo@version path:line` in `notes/K1-foxhound-competition.md` and `notes/K2-collie-competition.md`, which hold the full matrices. "B" built in code at `456479cff`, "S" specced only, "A" absent. No figure below was measured by this review.

### 5.1 Foxhound

**Where Foxhound already leads by construction** (built, verified): crash-safe resume from one portable run file with Records committed in the same transaction as their attempt (no competitor has exactly-once Records); rules the Frontier learns on evidence and reverts on contradiction; per-Label tier choice by comparing samples against the browser; Politeness shared across runs and processes; an egress gate that judges every resolved address (Spider checks literal IPs only); nine Export formats and a sandboxed SQL tab; a typed Error code with a retryable flag on every failure.

**Where it trails** (the rows that decide adoption):

| Capability | Foxhound | Leader and how |
|---|---|---|
| A crawl a program writes, with Labels and handlers | **A** in every SDK (K1-01) | Crawlee's `Router` and `requestHandler(context)`, Scrapy's callbacks, crawlee-rs's async closures: in-process |
| Default speed | browser-backed `auto` (O-13) and 12× behind Spider on the raw cell | Spider: one Tokio task per link, lol_html while receiving, an in-memory set |
| Proxy rotation | per-Session proxy **B**; HTTP tier ignores it (A2-01); tier→proxy mapping **A** | Crawlee's tiered proxies, Spider's per-request `ProxyStrategy` |
| Challenge solving | **A** (a Challenge ends `blocked`) | Spider's stealth/real_browser features; commercial unblockers |
| LLM extraction with a schema | **A** (no AI operation in either catalog) | Firecrawl's `json` format, crawlee-python's `PydanticAiCrawler` |
| PDF and Office to text | **A** in every ADR (A2-12) | Firecrawl |
| Hooks, middleware, plugins | only `sample_*` stages (K1) | Scrapy's middlewares, pipelines, signals and addons |
| Sinks | **A** | Scrapy feed exports and pipelines; Crawlee storages |
| Distributed crawl | handler Connections join one Run; Partitioned crawl **S** | crawlee-python's Redis queue; Spider's worker |
| Deploy | one executable, Daemon; no Dockerfile, no Helm | crw and Spider ship Docker images |

**Performance claims on record.** Foxhound 995 pages/s against Spider 11,766 on `just compare`'s raw cell (tiny pages, loopback, 16 in flight; spec #2138); 115–118 MB peak against 25 MB (spider-gap note §2). crawlee-rs publishes 2,326 pages/s at 1.32 ms CPU a page on 58 KB pages with ~80 links, and 856 pages/s at 100 ms RTT (`apify/crawlee-rs README.md`); OpenSpider ~2,080 pages/s over 100k URLs at 0.85 GB and 10/10 kill-resumes (`wojcikdominik/openspider README.md`). These use real page sizes and link counts; `just compare` does not.

**What would prove a lead, and what is missing.** The plan measures one thing well (the raw cell's instructions and wall, same work checked server-side). To prove a lead it needs, as cells with a bar:
1. **Steady-state rate and start-up as two figures**, not pages over process life (`report.rs:177-179`).
2. **Realistic pages**: 30–100 KB HTML, 30–100 links, duplicates and redirects, the Proving ground's `rtt-20`/`rtt-100` profiles, 50–1,000 hosts. crawlee-rs's own published conditions are a fair first target.
3. **The default configuration** (`fetch.tier: auto`, learning on, default Politeness), beside the tuned one, since that is what a user meets.
4. **A handler crawl** in TypeScript and Python (the JSON-RPC round trip per page and per `ctx.push`), against Crawlee's in-process handler. None exists (K1-02).
5. **Scale**: 1M and 10M URLs, time per admitted link past the memory budget (C4-03), against Spider with `disk` off and on (its `basic` features turn `disk` on, K1-05).
6. **Durable resume** against Scrapy 2.20, which now resumes after SIGKILL (`scrapy@2.20.0 docs/news.rst:921-933`); the arm is pinned at 2.19 (K1-04).
7. **Extraction quality** (main content and Markdown against a gold set) and **block rate** on protected sites: no cell.

### 5.2 Collie

**Where Collie already leads by construction**: the guarded click at 5 sequential CDP commands against Playwright's ~9 round trips (~13 commands), Puppeteer's ~9 and agent-browser's ~6 with a weaker check (K2 table); CDP over a pipe with no `Runtime.enable` and every engine script in an isolated world (stealthier than Playwright's default); a per-Session egress relay that judges every connection; typed Error codes; Playwright's names (ADR 0085), so the learning curve is the leader's.

**Where it trails:**

| Capability | Collie | Leader |
|---|---|---|
| Hold a Page from a program | **A** in every SDK (K2-01) | everyone |
| Locators | CSS only on the wire; 3 actions | Playwright's full algebra (`getBy*`, `filter`, `nth`, frames) |
| Frames, closed shadow roots | main frame, open shadow only | Playwright `frameLocator`, OOPIF; Stagehand `deepLocator` |
| Screenshots, PDF, video | **A** | all of them |
| AX snapshot for models, MCP server | **S**, at the order's end | Playwright core ships an `ai` snapshot with refs and an MCP server; agent-browser, browser-use, chrome-devtools-mcp are built on them |
| act / extract / observe, plan cache, self-repair | **S** | Stagehand: ActCache, AgentCache, selfHeal |
| Browsers | Chromium only; Firefox/WebKit via Playwright's driver **S** | Playwright: three engines |
| Stealth browser | the Goodfetch Chromium has no build, no host, no gate (`chromium/` holds a README; A4-03) | Camoufox, patchright, cloud vendors |
| Page load cost | every request paused in `Fetch` (O-11), ~15 sequential set-up round trips | Playwright enables `Fetch` only once a route, HTTP credentials or proxy credentials exist (`microsoft/playwright@v1.65.0 packages/playwright-core/src/server/chromium/crNetworkManager.ts:159-180`) and sends set-up at once |

**Performance claims on record.** The only timing is the lab's prototype: 21–33 % slower than Playwright on forms and clicks (ADR 0019); "the built engine has never been timed" (#2282). In the lab, Stagehand v4 ran 50 clicks in 945.5 ms against Playwright's 2,714.6 ms, because its driver runs inside the browser through `chrome.debugger` (K2-03).

**What would prove a lead.** #2282 builds a Collie cell against Playwright only, with raw JSON-RPC and no network latency. To lead, the bar must be "fastest at equal guarantees": per-action latency and CPU against Playwright **and** Stagehand v4 at 0, 20 and 100 ms driver-to-browser RTT (third-party cloud browsers are the field's growth; there a Collie click costs 5 network round trips, 3 after #2270, against Stagehand v4's 1); page-load time against subresource count (the `Fetch` pause); memory per Page at 16 and 100 Pages; and, once AI ships, tokens and success rate per step on the Proving ground's Evaluations against Stagehand and browser-use.

## 6. Decisions for the owner

These are the choices this review cannot settle by evidence alone. Each gives the concept, what competitors do, the options with what each gains and loses, and my recommendation. Competitor citations are pinned clones in `/mnt/HC_Volume_107255002/review-clones/` (`_manifest.tsv`); the reader note that holds the full trail is in brackets.

### D1. What counts as a lead

- **Concept.** A speed claim is a lead only if it beats the fastest tool that gives the same guarantees, in the configuration a user meets. Today the crawler bar reads against one Spider row with the default configuration forced off. The Collie bar is "no slower than Playwright".
- **What competitors do.** pagesift publishes where Spider still wins ("Still behind"). crawlee-rs states which HTTP client each side uses and publishes its page sizes and RTT (`apify/crawlee-rs README.md`). In the lab, Stagehand v4 ran 50 clicks in 945.5 ms against Playwright's 2,714.6 ms, because it runs inside the browser and checks little (ADR 0019, K2-03).
- **Options.**
  - (a) Keep today's bars. Easy to pass, but proves no lead, and a Spider user with jemalloc and no `disk` beats it.
  - (b) The best competitor figure per metric, at equal guarantees, in both the default and the tuned configuration. The claim survives any competitor configuration, at the price of more rows and arms (Puppeteer, Stagehand v4, OpenSpider, pagesift).
  - (c) (b), plus a published gap to the fastest unguarded tool, with `action.force` and `durability: fast` timed against it. This also shows what each guarantee costs.
- **Recommendation: (c).** It is the only reading under which "outperforming all existing ones" is a claim a sceptic cannot take apart, and it shows users what the guards buy. [K1 Q1, K2 Q1, T1b]

### D2. When a user can write a program

- **Concept.** The order builds the SDK, the MCP server and the agent surface at step 14, after thirteen refactor steps that change no operation.
- **What competitors do.** Playwright, Crawlee and Scrapy shipped their core page and crawler API long before integrations. Playwright's core now ships an `ai` snapshot with references and an MCP server. agent-browser, browser-use and chrome-devtools-mcp are built on those.
- **Options.**
  - (a) Keep the order. The refactor finishes sooner, but its figures never describe a program, and nobody can use either Product until the end.
  - (b) A TypeScript-first slice (Page, Locator, Crawl with handlers) plus the MCP server with an AX snapshot, beside the refactor on today's operations. The handler path's cost becomes measurable while the engine is rebuilt. It adds one more line of work in parallel and touches no refactor file.
  - (c) The slice after #2256 only. That avoids writing page reads the rework moves, but #2256 changes no operation, so the risk is small, and the wait is long.
- **Recommendation: (b).** [OP-01, OP-42; T6a Q1, K2 Q3]

### D3. Foxhound's default fetch tier

- **Concept.** Under `auto`, the HTTP tier's requests go out from a hidden page in the Session's browser, so that fingerprint and cookies match (`attempt.rs:886-895`). The first 3 requests of every Label on every domain also run in a full browser, to compare tiers (`tier_choice.rs:7-10`). A broad crawl therefore pays roughly two fetches per page, one of them in a browser.
- **What competitors do.**
  - Crawlee starts on got-scraping or impit (HTTP with browser header profiles and a cookie jar) and moves to Playwright only on failure. Its `AdaptivePlaywrightCrawler` predicts rendering per Label across hosts (hostname and path similarity) and samples about 10 % of requests (`renderingTypeDetectionRatio` 0.1).
  - Scrapy and Colly are pure HTTP.
  - Spider defaults to HTTP. Firecrawl fetches first, then uses a browser.
- **Options.**
  - (a) Keep browser-fetch under `auto`. The identity is exact, but every page costs a browser page open and close, a running Chromium is needed, and the published figures measure another configuration.
  - (b) An identified HTTP client by default: wreq with the Session's Chrome profile, headers on, and a cookie jar synced to the browser on hand-over. Tier evidence is learned per Label across domains. This runs at HTTP cost, with a small identity gap (TLS session binding, client-hint drift).
  - (c) Both as a setting, (b) by default, (a) for sites that bind cookies to the TLS session.
- **Recommendation: (c),** with standard Sessions sending the Session's browser-version header set and User-Agent, as ADR 0021 promises (OP-23). [C5 Q1, Q2; A5; K1]

### D4. Collie's default page costs

- **Concept.** By default every page pays for three features nobody turned on:
  - every request is paused in CDP `Fetch` (`interception.rs:1069-1079`);
  - live hiding runs `DOM.enable`, `CSS.enable` and three style-sheet rewrites per document;
  - every Session goes through the engine's egress relay, which costs HTTP/3 and a hop (`egress_relay.rs:1-4`).

  Each gives a guarantee: the Filter lists and Routes, hiding a Session's secrets from a watcher, and egress judged at the network layer. But the owner's rule is that an off state costs nothing.
- **What competitors do.** Playwright enables `Fetch` only once a route, HTTP credentials or proxy credentials exist (`microsoft/playwright@v1.65.0 packages/playwright-core/src/server/chromium/crNetworkManager.ts:159-180`, verified for this review), and sends page set-up at once. Puppeteer enables interception only on `setRequestInterception(true)` (not re-read here). No competitor judges every connection's resolved address.
- **Options.**
  - (a) Keep all three on. The strongest guarantees, but measured nowhere, and Collie pays for features the user did not ask for.
  - (b) Keep the relay as the egress guard, since it covers every connection, WebSockets and workers included. Pause in `Fetch` only what a Route, a Filter list's network rule or the navigation gate needs. Hide live only while a Live view or a recording watches. Each stays a setting.
  - (c) Turn all three off by default. Fastest, but it gives up egress judging, Collie's safety lead.
- **Recommendation: (b),** measured on the Collie cell with each one on and off, and with the relay's setting renamed for what it does (OP-75). [OP-15, OP-17, OP-75; C3, A1]

### D5. How the quality bar holds

- **Concept.** The Quality register's 33 Exceptions all expire on 2027-01-30. On that day `xtask register check` fails every gate, the docs gate included. Only deterministic counts hold a merge: every timed and instruction figure is informational while GATING is, and the drift reference is unpinned, yet the full gate spends 27 to 58 minutes building base and head for that informational comparison.
- **What competitors do.** rustc's perf triage and similar setups compare against a pinned reference and flag regressions per merge, with a noise threshold. The usual practice is a dated waiver per tracked item, not one date for all of them.
- **Options.**
  - (a) Move the shared date. It buys time but keeps the cliff.
  - (b) Give each Exception the date of the ticket that removes it, pin the drift reference now (it gates from its own pull request once pinned), and add one gating instruction row for a whole crawl. Stop the base-and-head build until #1932 sets ceilings.
  - (c) Drop expiry. Simplest, but the bar erodes.
- **Recommendation: (b).** [OP-29, OP-31; C7, A7]

### D6. What the decision record is for

- **Concept.** The 147 ADRs (3.7 MB) carry 622 "Amended by" blocks and 533 notes beside the text they replace. "Pending owner review" occurs 386 times in 71 ADRs, STYLE.md and TESTING.md, and TESTING.md runs to 91,590 words. A reader, human or agent, can no longer tell the current decision without reading every note.
- **What others do.** Michael Nygard's original ADR form ("Documenting Architecture Decisions", 2011) keeps each ADR immutable and supersedes it with a new one. Living design documents, such as the Rust reference beside its RFCs, keep one current text and leave history to version control.
- **Options.**
  - (a) Nygard: freeze each ADR and write a new one for each change. History stays clean, but this means many more files.
  - (b) Living ADRs: rewrite each to its current decision, with a dated changelog at its end. Implementation facts move to rustdoc. TESTING.md becomes a rule card of about 300 lines plus rustdoc. The 386 pending notes are accepted or rejected in one sitting.
  - (c) Keep amending. No disruption, but the drift grows with every change.
- **Recommendation: (b).** Git keeps the history; the reader needs the decision. [OP-36, OP-37]

### D7. Scope before users exist

- **Concept.** About 150 open tickets build for users or a cloud that do not exist:
  - the Client relay (#1943), CRDT working copies (#1995), the Building conversation (#2006) and the Host gate (#2023);
  - most of Cloud-readiness (#586, #587);
  - payments over x402 (#779 to #781);
  - the plugin ecosystem's index and distribution;
  - the first-publish machinery (#138 to #150, #202 to #210).

  They already add 13 counters to the core and three public contracts to the first publish.
- **What competitors do.** No crawler pays a site. Firecrawl and Browser Use use x402 to charge their own users (`firecrawl@v2.11.0 apps/api/src/lib/x402.ts`). None ships CRDT working copies or a relay protocol. Scrapy's built-in feed storages are five (`scrapy@2.20.0 scrapy/settings/default_settings.py:423-431`).
- **Options.**
  - (a) Keep them in the plan as now. Most complete on paper, but they hold contracts and counters on the paths being rebuilt.
  - (b) Defer them out of the campaign and the first feature steps, keeping the engine-side contracts (#1374, #1377, #1402, #1426, #1429), the `payment_required` Block cause and the Completeness mark. Payment would come as a Plugin.
  - (c) Cut them outright. It is irreversible in practice, since they were the owner's own asks.
- **Recommendation: (b).** [OP-53, OP-73; T4 Q4, T5, T6b]

### D8. The Goodfetch Chromium

- **Concept.** The stealth Access mode rests on a patched Chromium. It has no build, no host and no decided free build plan: `chromium/` holds a README, and #445 has been open since 2026-10-15. ADR 0076 also does not record the rented server.
- **What competitors do.** patchright patches Playwright's driver rather than the browser. Camoufox ships a patched Firefox. Cloud vendors run their own builds.
- **Options.**
  - (a) Build Linux first on the rented server. Stealth falls back to the basic Fingerprint method where no build exists, and ADR 0076 is amended to record the host. This keeps the promise on the platform crawls run on.
  - (b) Driver-level patches only, as patchright does. No browser build at all, but a weaker identity.
  - (c) Wait for all platforms together. Delays stealth everywhere.
- **Recommendation: (a),** with a ticket that refuses `Runtime.enable` under stealth unless a setting allows it. [OP-57, OP-83; A4, T5]

### D9. A Rust program's own handlers

- **Concept.** A Rust program that links the engine reaches it, and runs its own handlers and Hooks, through JSON-RPC serialized over an in-memory pipe (`crates/goodfetch-engine/src/transport.rs:52`; ADR 0024:3, :52). A Crawlee or Spider user's handler is a closure called in process.
- **What competitors do.** Spider and crawlee-rs call async closures in process. Scrapy calls Python callbacks in process.
- **Options.**
  - (a) Keep one wire for every language. One implementation, but Rust users pay serialization per page and per `ctx.push`.
  - (b) Have codegen emit a typed in-process dispatch over the same Operation catalog for the linked engine. No hop for Rust, the same contracts, and conformance runs both.
  - (c) A separate native Rust API. Fastest, but it forks the contract.
- **Recommendation: (b).** It meets "every feature a setting" (the linked engine stays a choice) and "outperforming" for the Rust case. [OP-27, OP-28; T6a Q4, C6]

### D10. One executable with every capability

- **Concept.** ADR 0057 ships one executable per Product with every capability linked in. The executable is 158 MB with 42 MB resident, against Spider's 15.8 MB and 6.7 MB. V8 alone takes 42.8 MB even when no script runs.
- **What competitors do.** Spider gates capabilities behind Cargo features. Playwright downloads browsers on demand.
- **Options.**
  - (a) Keep as is. Simplest to ship, but every user pays for every capability.
  - (b) Keep one executable, but load V8 and other heavy parts lazily, or as a pinned artifact on first use (the Browser cache already does this for Chromium), and count fixed memory per capability in #2165.
  - (c) Cargo features. Smallest binaries, but against the "capability is a setting, never a Cargo feature" rule.
- **Recommendation: (b).** [OP-63; A2]

## 7. What I could not check

- **No build, test or benchmark**, by the brief's rule, since three reviewers share this machine. Every performance figure here comes from the project's own records:
  - the Spider-gap measurement `rnd/research/performance-and-benchmarks/2026-11-06-spider-gap.md`, read at `origin/spec/1577` cc72b0f93;
  - the Quality register in TESTING.md;
  - the spec bodies and ADR 0019's lab figures.

  None was re-run. Where those records disagree (the register against the gap note), I used the newer one and said so (OP-30). The 12×, 4.30×, 61-syscall and 115 MB figures are the gap note's, on loopback with tiny pages.
- **Competitors were read, never run.** Their capabilities come from the pinned clones (`_manifest.tsv`); their published speeds come from their own READMEs (crawlee-rs, OpenSpider) and were not reproduced.
- **What the code does at run time was inferred from reading.** This covers the held admission (OP-06), the 256-call stall (OP-12), the reader falling 4,096 events behind (OP-19) and the leased item left after a failed outcome write (OP-61). Each was read end to end in code; none was triggered. OP-61 has low confidence for that reason.
- **Platforms other than Linux x64.** The Release suite has never passed a cell, and I did not look at macOS, Windows, arm64 or musl behaviour beyond the build files (OP-33).
- **LSP coverage.** rust-analyzer indexes the main checkout only, at b4c35e5d5, whose code is identical to 456479cff. Readers used it for symbol maps, references and callers where it answered. Other claims were checked with grep and `git show 456479cff:<path>`, and each reader note says which.
- **Tracker reading depth.**
  - T4 read the titles, acceptance criteria and blockers of all 258 of its tickets, but only about 30 bodies in full.
  - T5's native-dependency reads hit GitHub's rate limit, so it used each body's "Blocked by" section, which differs from the tracker in places (OP-40).
  - The merged-but-open counts (94, 51, 26) come from three readers with overlapping scopes, matched against `main`'s merge commits and the archived `partial.txt`. They were not deduplicated across readers, and each remaining part was not verified in code.
  - Tickets edited after the 16:56 UTC dump are not reflected.
- **Not every ADR line.** Each ADR group reader read its ADRs in full. The competitor tables inside the ADRs were re-verified only where a finding rests on them (Scrapy defaults, Crawlee's adaptive predictor, Spider's defaults).
- **Two outside references in section 6 come from general knowledge and were not fetched in this review:**
  - Nygard's 2011 ADR form (D6);
  - rustc-perf's per-merge comparison practice (D5).

  In D4, Playwright's interception rule was re-read in its clone; Puppeteer's rests on general knowledge.
- **The earlier reviews** were read after my findings were drafted, by a fresh subagent given only my findings and those folders. I spot-checked its marks (appendix A). Each finding's mark is that reading, not a second independent review.
- **Sibling reviews** (`fable/`, `gpt/`, `consolidation/`) were not opened, as the brief requires.

## Appendix A. The findings against the earlier reviews

After drafting my findings, I had a fresh subagent mark each one against the four earlier reviews, given only `findings.tsv` and those folders. The detail and its method are in `notes/E-earlier-reviews.md`. Short folder labels refer to the earlier review bundles: `arch/` is the 2026-11-10 architecture review (`../../2026-11-10-architecture-review/`), `assess/` is the 2026-11-09 assessment, and `untangle/` is the 2026-11-08 untangle review.

**Counts:** 26 new, 22 confirming, 34 partly confirming, 4 contradicting. The comparison rests on keyword search over the earlier folders, so a "new" mark can miss an earlier mention worded differently.

### The four contradictions, checked

- **OP-29: partly right, and the finding is corrected.** The architecture review's reassessment (`arch/reassessment.md:23`) says a counted figure against a competitor "already blocks a merge, by decision". In code at 456479cff, the register's 91 Enforced rows of deterministic counts do fail a merge (`xtask/src/counts.rs:1085-1170`). But every timed and instruction figure is only noted while `GATING` is Informational (`xtask/src/perf.rs:254-290`). The ratio against Spider blocks only once #1932 sets its ceiling (`TESTING.md:1477`, "owner's report, until #1577 sets its ceiling"), and the drift reference has no pinned build (`TESTING.md:1478`). My first wording, "no performance check holds a merge", overstated it. The finding now reads "no timed or instruction figure holds a merge".
- **OP-32: the finding stands, with a nuance added.** `arch/report.md:45` calls framing and handshake "sound … and fuzzed". The fuzz targets exist and their committed seeds and crashers are replayed as unit tests (`TESTING.md:1622-1640`). But `just fuzz-check` only compiles them, and the justfile says "no fuzzing runs" (`justfile:1349-1351`). Replaying a fixed corpus is not fuzzing.
- **OP-47: it goes against an owner decision, and I keep it as a recommendation.** On 2026-11-10 the owner placed the click burst inside #2256's rework, and deferred sending set-up commands together to #2183's measurement (`arch/decisions/g3-page-and-session-owners.md:211-220`, `:308`). I would take the burst first, because sending three input events as one burst changes no Page's state (`crates/goodfetch-page/src/driver.rs:1120-1127`). I would read the set-up wait in #2282, earlier than #2183. Both are flagged in `findings.tsv` (OP-16, OP-47) and in section 4.
- **OP-79: no real contradiction.** `arch/report.md:52` rates the Resource governor sound on its locking. The finding is about what it reads: the engine's own CPU only, not its browsers'.

### Earlier points my findings do not carry, and where they stand

The subagent listed 15. I searched the tracker dump for each. Most are already tickets that the architecture review published, and I read them under their specs in section 3:
- An attempt that panics never settles: **#2285**.
- Learned-rule evidence grows without bound: **#2287**, in part; the evidence written with learning off is not named in it, and should be.
- Served pages held in `Mutex<Pages>`: **#2288**.
- Event dispatch and the pending map: **#2264**.
- The Daemon's state behind a mutex: **#2290**.
- Browsers off Unix: **#2293**.
- The zstd window: **#2187** and **#644**.
- Admission state the memory-first design does not place, and the reclaim charging Slices whole: **#2138**, **#2168** and **#2169**. These are open questions inside #2138's tickets that my OP-46 does not cover.

- Run-fixed work rebuilt per URL (`Bounds::read`, `PayloadRules::read`): **#1896** and **#2244**.

They are sound points, and the review agrees with them. Two are not tickets I could find:
- content decoding inline on the async worker for bodies up to 64 MiB (`arch/code/fetch-transport.md:68`);
- the light-browser bridge's missing deadlines (`untangle/recheck/foxhound.md:32`), which my OP-81 should carry.

### Each finding's mark

| id | mark | earlier source (path:line or heading) | reason (≤ 30 words) |
|---|---|---|---|
| OP-01 | confirming | arch/report.md:23, :195; Decision 4 (:441-453); arch/reassessment.md:34 | No SDK holds a Page, Session, Locator or Crawl. The report still placed the SDK after the campaign (report.md:390), so it disagrees on the reorder. |
| OP-02 | confirming | arch/report.md:312, §5.2 (:318-320) | 462 B pages over loopback, wall time from spawn to exit, no cell at the defaults, Collie never measured. reassessment.md:11-14 adds bench/ is decided, not built. |
| OP-03 | new | none (only arch/digests/adr-0031-0044.md:447 relays ADR 0044's note) | No review flags the HTTP tier ignoring the Run's proxy. assess/code-health.md:162 and arch/decisions/g2-run-services.md:35 touch proxy errors only. |
| OP-04 | partly confirming | arch/report.md:27, :179 (N8), :320; arch/verified.md:129-130; arch/independent-check.md:19 | The browser path under auto is stated; independent-check limits it to code-free crawls and notes robots.txt and sitemaps go over plain HTTP. The first-3-rendered sample is not said. |
| OP-05 | partly confirming | arch/report.md:63; assess/run-state.md:259, :266 | Serial waits on the loop, #2138 as the fix, and the 1 % test taken at the wrong moment are said; the metric critique of #2243 is only partly there. |
| OP-06 | confirming | arch/report.md:75, :372 (6.2 item 6); arch/verified.md:61; arch/independent-check.md:56; arch/understanding.md:148 | Admission is given back only after analysis; a slow parse holds a fetch slot. |
| OP-07 | confirming | wiki/research-spider-gap-20261106.md (R1, R7; :166, :182); arch/verified.md:38; arch/report.md:383 | R1 and R7 measured and untouched; progress serialized per page. The order already put #2133 and #2134 first. |
| OP-08 | confirming | arch/reassessment.md:39 (§2); arch/report.md:208 | politeness.domain.delay and concurrency have no default; #1499 builds it; ADR 0086's caps are not in the catalog (#684). |
| OP-09 | new | none | No review says a Recipe or model Client can switch off security.resolved_ip_check. |
| OP-10 | new | none (arch/digests/specs-610-2023.md relays #1937's carriage rule only) | No review questions trusting the surface a Client declares at hello. |
| OP-11 | new | none | No review says the Run Verdict is a constant. |
| OP-12 | partly confirming | arch/code/engine-rpc.md:187; arch/traces/collie-action.md:98 | The 256-call read stop is noted as a soft bound; neither says replies, $/cancel and $/credit are stuck behind it. |
| OP-13 | partly confirming | arch/report.md:110 (N1); arch/verified.md:46 | N1 names disk work and lock retries inside the registry loop for start and resume; the other commands and the health probes are not said. |
| OP-14 | new | none (assess/run-state.md:38, :40 and arch/traces/browser-tier-page.md:34 describe the threads) | The writer and checkpointer threads are described, never called a per-Run cost. |
| OP-15 | confirming | arch/report.md:88, :159 (N6); arch/verified.md:84; arch/code/page-interception.md:170 | Every request paused with `*`; the default Filter lists keep Fetch on, so #1895's clean Session gains nothing. |
| OP-16 | confirming | arch/report.md:159, :162; arch/traces/browser-tier-page.md §11a | 37 commands, 13 awaited in turn before Page.navigate; Playwright's Promise.all. "The register counts commands, not the critical path" is new. |
| OP-17 | partly confirming | arch/traces/browser-tier-page.md:107, :116; arch/report.md:89 | DOM.enable, CSS.enable and three refreshes from hiding are traced; :225 says "Live hiding does have a real off", so the cost of the default is only partly raised. |
| OP-18 | partly confirming | arch/report.md:248; arch/code/surfaces.md:230 | CSS-only Locator, a click with no option and no screenshot are said; that the closing tickets sit under #576 outside the order is new. |
| OP-19 | confirming | arch/code/page-driver.md:171 (W9); arch/decisions/g3-page-and-session-owners.md:50, :143-147 | FellBehind becomes Disconnected, then page_crashed; the owner decided page_events_lost. The Usage-charge part is new. |
| OP-20 | confirming | arch/traces/collie-action.md:72, :99; arch/traces/browser-tier-page.md:175 | Each command awaits a send to the CDP log actor; per batch create_dir_all and an append open; on with no off state. |
| OP-21 | partly confirming | arch/code/extraction.md:165; arch/traces/http-tier-page.md:72 | Separate main-content runs for signature, format and exact share, and an extra ServedPage clone, are said; the "parsed twice, up to four clones" sum is not. |
| OP-22 | partly confirming | arch/code/extraction.md:96, :206-207; arch/report.md:76, :307; arch/notes-own-reading.md:72 | Per-page rule lists, linear matching and the `*` selector are said; #2164 missing removal.rs:299 and keeping `*` is new. |
| OP-23 | partly confirming | arch/report.md:215; arch/code/fetch-transport.md:147 (W5) | wreq built and wired into no Run, below Crawlee on fingerprint; the missing User-Agent, headers and cookies are not said. |
| OP-24 | confirming | arch/report.md:73, :139-141 (N4); arch/independent-check.md:40 | Two or three whole-body copies; F1.bytes_allocated 234.45 against 2; no spec owns it. |
| OP-25 | confirming | arch/report.md:99, :269; arch/independent-check.md:82 | The generators read no operation kind and emit one flat surface, against ADR 0099. |
| OP-26 | new | none | No review mentions pydantic model_construct leaving nested dicts. |
| OP-27 | new | none | No review raises the JSON-RPC pipe inside a Rust program, or a zero-hop handler path. |
| OP-28 | new | none | No review counts per-ctx.push, per-Hook and per-field round trips. |
| OP-29 | contradicting | arch/reassessment.md:23; arch/independent-check.md:71 (against arch/report.md:322) | report.md:322 agreed nothing fails today, but the reassessment says a counted ratio against Spider "already blocks a merge, by decision" (TESTING.md:1475). gate-health.md:146 confirms the perf step's cost. |
| OP-30 | confirming | arch/report.md:305; arch/independent-check.md:30; arch/understanding.md:154 (§7 item 9); assess/run-state.md:261 | The register's 22.799 predates the pass; the gap measurement reads 4.30. |
| OP-31 | confirming | arch/report.md:310; arch/decisions/g1-measurement-and-gates.md:32; arch/decisions/g3-page-and-session-owners.md:87, :182, :333 | X1-X35 expire 2027-01-30, and an expired Exception blocks "every merge, through the register check". |
| OP-32 | contradicting | arch/report.md:45; arch/code/engine-rpc.md:167 | The architecture review rated framing and handshake "sound … and fuzzed". assess/gate-health.md:146 lists a "fuzz check" step but never says whether it runs a target. |
| OP-33 | confirming | assess/code-health.md:15, :310, §7 (:336-351); arch/notes-own-reading.md:62 | Four Release runs, no green cell, MSVC failed; main did not compile for Windows before #2234. |
| OP-34 | partly confirming | assess/spec-1838.md:247; untangle/review/reading-xtask-src.md:87 | The mandate asks for figures on the shipped musl executable and no estimate counts them; --shipped-target not exercised. That every acceptance before step 11 is on gnu is not said. |
| OP-35 | partly confirming | assess/code-health.md:288-299; assess/gate-health.md:14 | quarantine.toml empty, five flaky-test issues open, incremental gate reused almost nothing. The 20k and 7k line counts are new. |
| OP-36 | partly confirming | arch/work/partA-adr-0001-0030.md:82; partA-adr-0077-0086.md:58; partA-adr-0087-0098.md:78; partA-adr-0099-0106.md:71; partA-adr-0107-0127.md:59; arch/understanding.md:155 | Slice readers note most notes are "agent decision, pending owner review"; the corpus-wide counts and the claim that the record no longer states decisions are new. |
| OP-37 | partly confirming | arch/understanding.md:155 (§7 item 8); arch/work/partA-adr-0031-0044.md:60; arch/digests/specs-610-2023.md:64 | ADRs 0031, 0037, 0087-0098, 0120 carry no note of 0137; #611 names the Console. The full count and GLOSSARY are new. |
| OP-38 | confirming | assess/batching-audit.md:160; assess/code-health.md:311 (drift 3) | #1749 is in no step of rollout-order.md; the Console is still in the tree. The effect on measurements is new. |
| OP-39 | confirming | assess/batching-audit.md:158; arch/understanding.md:41, :159; arch/verified.md:44; assess/code-health.md:299 | 109 of 111 flagged-done tickets still open; ticket state unreliable; #1548 and #2108 open though built. |
| OP-40 | partly confirming | assess/review-2241.md:78-83 (S6); arch/understanding.md:158 (§7 item 11) | Listed specs carry no Existing code list; feature specs cite no ADR after 0129. Blindness outside the campaign, with counts, is new. |
| OP-41 | new | none (assess/batching-audit.md:157 counts cross-spec links, not splits by body size) | No review ties GitHub's body-size split to "one spec, one run" breaking. |
| OP-42 | partly confirming | arch/report.md:252, :263, :291; arch/verified.md:98 | No act/observe/extract, below Stagehand. The report's Decision 4 (:441-453) put the SDK before the agent surface, so it disagrees on the order. |
| OP-43 | partly confirming | arch/report.md:334; arch/decisions/g1-measurement-and-gates.md:50, :217 | "Scenario 2 has no competitor"; the Guard's one timing against Playwright was a miss; "no slower than Playwright" is a target. The Stagehand figure and the new arms are new. |
| OP-44 | partly confirming | assess/code-health.md:241, :256-259; assess/spec-1838.md:13; assess/review-2241.md:108 | spec/1838 has 12 commits, two tickets built, far behind main, no PR. The three-bundle split is new. |
| OP-45 | partly confirming | assess/run-state.md:243-247 (G2), :266 | The fingerprint visited set cannot be exact, read-free and 24 B; the 1 % test is mistimed. #2243's Spider-hop premise and #2176's trials are not said. |
| OP-46 | partly confirming | assess/run-state.md:253 (G5), :223 | At batch, a read after add_seeds or retry_failed can miss; the acknowledgement point for "full" is not raised as such. |
| OP-47 | contradicting | arch/report.md:388, :394; arch/decisions/g3-page-and-session-owners.md | The report ordered N2's owners before the CDP cuts because #1892/#1893 are per-page state; the owner adopted it. arch/reassessment.md:35 partly agrees on the CDP boundary (#739). |
| OP-48 | partly confirming | arch/independent-review-of-publication.md:103 (S9), :147 (M5) | #2265 carries every reader; out-of-process frames and workers reaching one reader is open. "Decided nowhere" and the 4,096 buffer are new. |
| OP-49 | partly confirming | arch/code/engine-runs.md:104; arch/decisions/g2-run-services.md:285; arch/report.md:110 | A Run clone copies a String, a PathBuf and a Runs ("at least four heap allocations"). independent-review S2-S3 (:60, :76) found gaps in #2257 this finding omits. |
| OP-50 | partly confirming | wiki/research-browser-gap-20261106.md; arch/notes-own-reading.md:26; arch/report.md:361 | 795 against 164 CPU-s and the projected 45 s miss are said. arch/independent-check.md:30 calls the browser bar "unknown, not missed"; #2182's size is new. |
| OP-51 | partly confirming | arch/report.md:359 | #2165's thread defaults measured on scenario 1 alone; measure #2200's defaults last. The cold-path risk and Collie's missing measurement are new. |
| OP-52 | new | none (assess/run-state.md:297 is about #1931's blockers only) | No review says #1931's first criterion cannot pass or that "full against fast" is stale. |
| OP-53 | new | none (arch/understanding.md:67-68 lists the specs without judgement) | No review judges the person-facing and cloud bets as premature. |
| OP-54 | new | none | No review says whole-spec runs force building unconsumed machinery. |
| OP-55 | new | none | No review mentions PDF or Office conversion. |
| OP-56 | partly confirming | arch/understanding.md:157 (§7 item 10) | #1836 designs on a Frontier in the run file and never mentions #2138. Record diffs against Firecrawl's Monitors are new. |
| OP-57 | partly confirming | assess/batching-audit.md:134; arch/work/partA-testing-md-part2-and-docs.md:36 | #445 "Decide the free Chromium build gate" is open and holds 30 tickets. The Runtime.enable rule under stealth is new. |
| OP-58 | new | none | No review mentions domain-bound Secret placeholders or public suffixes. |
| OP-59 | confirming | arch/traces/browser-tier-page.md:57, :241; arch/report.md:90; wiki/research-browser-gap-20261106.md:130, :145 | A SHA-256 over every file of the build at each launch. |
| OP-60 | confirming | untangle/survey/protocol-sdks.md:165-168 | paid_fetch.* and wall.domains have no reader; security.secure_delete off changes nothing. |
| OP-61 | new | none (arch/report.md:147-155, N5, is about panics) | No review says a failed outcome write leaves a lease while the Run still completes. |
| OP-62 | new | none (assess/browser-pool.md:164 is a different escalation point) | No review says no tier maps to a proxy or that a browser Challenge ends blocked. |
| OP-63 | confirming | wiki/research-spider-gap-20261106.md:117, :186; arch/work/partA-adr-0087-0098.md:16 | 158 MB binary, 42 MB resident, ADR 0057's one binary with every capability; V8 +42.8 MB. |
| OP-64 | confirming | arch/independent-check.md:19 (limit a); arch/verified.md:63 | SetTier::Unset: a program's crawl at the default takes Choosing::Alone, unlike explicit auto. |
| OP-65 | partly confirming | arch/report.md:344 | The report proposed medians with a rank test, implying no verdict rule today. Extraction quality against competitors is not raised. |
| OP-66 | confirming | arch/report.md:50; arch/code/engine-state.md:241; assess/review-2241.md:199; arch/code/frontier-data.md:111 | Two ungrouped transactions a Permit, 13 preparations, sharing defaults to shared (E6.transactions 6.924), robots.txt parsed again (13). |
| OP-67 | partly confirming | arch/code/frontier-data.md:111; assess/run-state.md:259 | Each request re-reads and re-parses the shared robots.txt in a Politeness transaction. The inverted #1899/#2172 edge is new. |
| OP-68 | confirming | arch/code/fetch-transport.md:94 | A Page check's glob or regex compiled per document, Regex::new on no counted row. |
| OP-69 | partly confirming | arch/code/extraction.md:96; arch/report.md:307 | The `*` selector and 178 k against 62 k are said; that #2188 keeps it without an instruction figure is new. |
| OP-70 | partly confirming | assess/run-state.md:297; arch/independent-review-of-publication.md S11 (:107), S15 (:128) | Earlier versions of the order disagreed with the tracker on step 10 and step 12; the four statements at b4c35e5d5 and the file overlaps are new. |
| OP-71 | partly confirming | arch/independent-review-of-publication.md:29-40 (B2, B3); arch/report.md:271 | #1603, #2232, #723 unblocked though they must wait; feature specs would add to Run and PageDriver. The 50-ticket count and named collisions are new. |
| OP-72 | new | none | No review lists these cross-spec duplicate or contradicting tickets. |
| OP-73 | new | none | No review judges x402 paid fetches or the Sinks inside #582. |
| OP-74 | new | none | No review says #1749/#1752 would delete the Browser cache's format. |
| OP-75 | partly confirming | arch/code/page-interception.md:35, :112; arch/competitors/crawlee.md:237 | A relay per launched Session by default, every byte through the engine. arch/report.md:258 rated the relay "above" competitors; the HTTP/3 cost is new. |
| OP-76 | partly confirming | arch/report.md:248; arch/traces/collie-action.md:23 | CSS-only Locator with no option is said; the missing navigation event and page.url round trip are new. |
| OP-77 | new | none | No review counts the four Rust JSON-RPC Client stacks. |
| OP-78 | new | none (arch/code/engine-runs.md:155 only says Checkpoints run off the loop) | No review raises the whole-file copy, sync and hash at every stop. |
| OP-79 | contradicting | arch/report.md:52; arch/code/engine-state.md:36 | The report rated the Resource governor "sound" (two short critical sections; #1889 for its sampler's reads). It judged locking cost only, not the CPU input or the halving rule. |
| OP-80 | partly confirming | assess/run-state.md:243-247 (G2) | G2 shows #2169's visited set needs run-file reads to stay exact. The fixed 512 KiB cache past the budget and the 1M/10M admission row are new. |
| OP-81 | new | none (untangle/recheck/foxhound.md:32 flags the bridge's deadlines, a different problem) | No review says one Lightpanda process per request, with no proxy or cookies. |
| OP-82 | new | none (arch/notes-own-reading.md:41 only relays ADR 0143's 197 s rejection) | No review asks to re-measure ADR 0143's layout defaults after the CDP cuts. |
| OP-83 | new | none (arch/grilling/g1-measurement-and-gates.md:21 cites AGENTS.md Money for the server) | No review says ADR 0076 does not record the rented server. |
| OP-84 | new | none (arch/work/partA-testing-md-part1.md:42 lists skew as "not said") | No review raises the growing cost of the released-minor skew matrix. |
| OP-85 | partly confirming | arch/notes-own-reading.md:77 | Notes ADR 0138 as built: "the Page signature reads the page as served, not the cleaned page". The overlay risk and the proving-ground corpus are new. |
| OP-86 | new | none (arch/understanding.md:67 and assess/batching-audit.md:120 list #1937 without judging its size) | No review says #1937 is five specs in one. |
