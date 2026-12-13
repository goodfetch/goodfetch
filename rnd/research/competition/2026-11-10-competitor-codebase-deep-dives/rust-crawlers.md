# Competitor reading: the four other Rust crawlers of spec #2212

Read on 2026-11-10 from the clones under `/mnt/HC_Volume_107255002/review-clones/`. Nothing was built or run: every count is read from code, every figure is the repository's own.

**Citations.** `CR:` is `crawlee-rs@07dd632:crates/`, `PS:` is `pagesift@v1.2.4:`, `PSc:` is `pagesift@v1.2.4:crates/`, `OS:` is `openspider@v1.0.0-beta.3:crates/`, `OSd:` is `openspider@v1.0.0-beta.3:`, `CB:` is `crawlberg@v1.13.0:crates/crawlberg/src/`, `CBr:` is `crawlberg@v1.13.0:`. Goodfetch's side is cited as "reported": `T-http` is `traces/http-tier-page.md`, `CD` is `code/crawl-delivery.md`, `CS` is `code/crawl-state.md`, `ES` is `code/engine-state.md`, `UN` is `understanding.md`. Spider's side is `competitors/spider.md` (`SP`), a sibling report. Marks: **[code]** I read the code that does it, **[docs]** its own documentation says so, **[claim]** a figure it asserts.

**Method.** The LSP answered on a clone: `documentSymbol` on `crawlee-rs/crates/crawlee-utils/src/lib.rs` returned its 8 modules. I used it once, then `rg` and Read. Source comments are in Chinese (pagesift) and German (OpenSpider); quotations below are my translations. Read in full: each crawler's loop, pagesift's frontier, CPU pool and crawl harness, crawlee-rs's queue, backends and HTTP pipeline, OpenSpider's writer-thread header. Everything else named below was read in part or by header; "Not verified" says what.

## Summary of the four

| | crawlee-rs | pagesift | OpenSpider | crawlberg |
|---|---|---|---|---|
| Kind | library, Apify's port of Crawlee | one binary: scraper, crawler, document converter, API server | desktop SEO crawler with CLI and MCP | library with 14 bindings, CLI, REST, MCP |
| Frontier lives | behind a trait: files or memory | in the crawl's own future | RAM window plus the SQLite crawl file | behind a trait: memory |
| Durable by default | yes, files under `./storage` | no (yes for server jobs) | yes, one SQLite file per crawl | no |
| Its speed claim against Spider | none | throughput and memory, see §P5 | none | none |

---

# A. crawlee-rs

## A1. Identity

`apify/crawlee-rs`, default branch, commit `07dd6329`, 2026-11-09; no tag, no release. Version 0.1.0 (`Cargo.toml`), Apache-2.0, Rust edition 2024, `unsafe_code = "forbid"` for the workspace. Size: 23,340 lines under `crates/*/src` in six crates, 679 more in `integrations/crawlee-impit`. It says it is "a port of Crawlee to Rust, focused on what Rust is better at than JavaScript for crawling: fast HTTP crawling, HTML parsing and JSON processing"; "Status: early" (`README.md:3-9`) [docs].

## A2. How it is built

- **Process model:** a library inside the caller's Tokio runtime. One `BasicCrawler` runs one task loop; each request is one task in its `JoinSet` (`CR:crawlee-basic/src/crawler.rs:1168-1194`) [code].
- **Main types:** `BasicCrawler<P: Middleware<BasicContext>>` (the loop, retries, sessions); `RequestManager` (trait; `RequestQueue`, `ThrottlingRequestManager`, `RequestManagerTandem`, lists and sitemap loaders implement it; `CR:crawlee-core/src/storage/request_queue.rs:28-102`); the four-trait `StorageBackend` with a file-system and a memory backend; `StorageTransaction` (one per attempt); `ConcurrencySystem` (autoscaling); `SessionPool`; `Services` (configuration, storage, events) [code].
- **Concurrency:** what bounds work in flight is `ConcurrencySystem`: fewer than `desired` tasks running, between `min_concurrency` 1 and `max_concurrency` 200, `HttpCrawler` and `HtmlCrawler` starting at 10, scaled by 5 % every 10 s on memory, CPU, runtime lateness and storage rate limits (`CR:crawlee-basic/src/autoscaling/mod.rs:1-21, :122-124`). Shared state sits behind `parking_lot::Mutex` values (the dedup cache, the memory queue, the throttling state, the document slot); wake-ups are `Notify` [code].
- **State:** by default files under `./storage` in Crawlee's shared on-disk format, one JSON file per request, written by the external crate `crawlee-storage` (a git dependency; `Cargo.toml:22`, `CR:crawlee-core/src/storage/file_system.rs:1-16`). Statistics, sessions and `use_state` are saved to the key-value store every 60 s and at the end (`README.md:121-136`) [docs]. The default storages are purged at start unless `CRAWLEE_PURGE_ON_START=false` [docs].
- **Extension:** a typed middleware chain `BasicContext → HttpContext → HtmlContext` (`Then`), pre- and post-navigation hooks, error and failed-request handlers, custom load signals, a replaceable `HttpClient`/`Transport`, `RequestManager`, `StorageBackend`, `ProxySource`. All in process [code].

**How far it is.** Present and exercised by tests: `BasicCrawler`, `HttpCrawler`, `HtmlCrawler`, both storage backends, request lists and the tandem, sessions and proxies, autoscaling, statistics, events and saved state, robots.txt, sitemaps and a background sitemap loader, the throttling manager, three templates, and 755 golden checks replayed against outputs of Crawlee for JS (`README.md:211-228`) [docs]. Not there, by its own list: the side-by-side crawl comparison, an Apify SDK crate, browser and adaptive crawlers (`README.md:230-239`). Also absent from the tree though named in `docs/plan.md`: a CLI crate, an OpenTelemetry feature, CSV export. The only `unimplemented!()` calls are in test doubles (`CR:crawlee-core/src/transaction.rs:249-302`). The TLS-impersonating transport (`impit`) sits outside the workspace because it needs patched dependencies (`integrations/crawlee-impit/Cargo.toml:11-21`).

## A3. One page end to end (`HtmlCrawler`)

1. **Loop.** `task_loop` reaps finished tasks, asks `concurrency.can_start_task()` and `request_manager.check_readiness()`, registers the start and spawns `run_task` (`crawler.rs:1171-1197`). **Hand-off 1.** It then waits on a join, "requests added", a nudge, a scheduled wake or a 500 ms tick (`:1204-1220`).
2. **Task takes its own request.** `fetch_next_request()` on the manager (`:1317-1322`): the memory backend locks its state, scans `pending` for the first entry not in progress and clones the `Request` (`memory.rs:423-426, :548-556`).
3. `process_request` (`:1383`): robots.txt when on (`:1387`), a Session (`:1403`), a `RequestScope` holding a `StorageTransaction` (`:1416`).
4. **Pipeline.** `HttpPipeline::run` (`CR:crawlee-http/src/http.rs:725-834`): hooks; the URL parsed (`:570`); `send_request_streaming` on a `reqwest::Client` kept per (proxy, TLS verification) pair (`CR:crawlee-http-client/src/reqwest_transport.rs:1-6`); the content type checked before the body is read (`:766-767`); a 429 becomes a pacing signal without reading the body (`:781-787`); the body collected into one `BytesMut` sized from `Content-Length` (`CR:crawlee-http-client/src/lib.rs:109-112, :182-193`).
5. **Handler, in the same task.** `with_html` parses the DOM once on Tokio's blocking pool and caches it behind a mutex (`http.rs:522-530`; `html.rs:239-243`). **Hand-off 2, only if the handler asks for a DOM.** `enqueue_links` runs one `lol_html` pass in the handler's task (`html.rs:285-293`; `CR:crawlee-utils/src/links.rs:42-62`), then adds requests to the manager **at once, outside the transaction** (`CR:crawlee-basic/src/context.rs:330`): the dedup cache under a mutex, then the backend (`request_queue.rs:440-478`). `push_data` serializes once and journals the bytes (`transaction.rs:65-73`).
6. **Commit.** `transaction.commit()` (`crawler.rs:1429`): key-value writes, then one push per Dataset (`transaction.rs:146-186`). **Durable write 1** (file backend). Then `mark_request_as_handled` (`:1456`). **Durable write 2.**
7. The task ends; the loop's `join_next` fires.

Count: one spawn and one join per page, one optional blocking-pool hop, two storage calls after the handler plus one per enqueue batch.

## A4. What makes it fast or capable; weak points

- **The task, not the loop, fetches the next request,** "so that fetches overlap" (`crawler.rs:1160-1162`): the loop's serial work per page is a readiness check and a spawn [code].
- **No DOM for links:** one streaming pass; the DOM is built lazily, once, off the I/O threads (`html.rs:1-6`) [code].
- **A body stays `Bytes`; valid UTF-8 is validated with SIMD and borrowed** (`README.md:189-190`) [docs].
- **Items are serialized once** into `RawValue` bytes that the journal and the backend move (`transaction.rs:1-8`) [code].
- **A direct-mapped dedup cache of 2^20 64-bit fingerprints, 8 MiB,** in front of the backend (`request_queue.rs:211-262`) [code].
- **Weak points its code shows.** The memory queue's `next_pending` is a linear scan over pending entries that skips those in progress, under one mutex (`memory.rs:423-426`). Enqueues are not part of the request's transaction, and a commit that fails half-way can duplicate Dataset pushes ("dataset pushes are not [idempotent]", `transaction.rs:142-145`). The file-system queue's write path is not in the repository.

## A5. Its performance claims

All [claim], `README.md:47-71`: 5,000 pages, no latency, concurrency 50: crawlee-rs 2,326 pages/s, 1.32 ms CPU per page, 120 MiB peak RSS; Crawlee for JS `CheerioCrawler` 87 pages/s, 13.46 ms, 386 MiB. 2,000 pages, 100 ms latency, concurrency 100: 856 pages/s against 81. Setup: 4 vCPUs, one run each, a local fixture of 58 KB pages with about 80 links, **storage in memory**, concurrency pinned. Its harness (`CR:crawlee/examples/bench_crawl.rs`) crawls `bench_server` in another process and reads `utime + stime` from `/proc/self/stat` and `VmHWM` from `/proc/self/status` (`:24-40`). It measures against Crawlee for JS only; the handler parses the DOM, runs three selectors on 20 products, pushes one item and enqueues links.

---

# P. pagesift

## P1. Identity

`YOLOW92/pagesift`, tag v1.2.4, commit `07a7053e`, 2026-11-09. Version 1.2.4 (`Cargo.toml`, `[workspace.package]`; the review's manifest file lists 0.1.0). AGPL-3.0-only with a commercial licence offered. Rust edition 2024. Size: 269,613 lines under `crates/*/src` in 38 crates, of which `pagesift-engine` 17,260, `pagesift-net` 14,619, `pagesift-frontier` 3,446, `pagesift-policy` 5,404, `pagesift-flow` 704, `pagesift-store` 3,293, a vendored TLS stack `pagesift-rustls` 49,347, PDF and Office readers 47,986. It says it is "the web and document layer for AI agents: any URL, document, email, archive or source file in, clean Markdown or JSON out" (`README.md:7`). Crawling is one of its capabilities.

## P2. How it is built

- **Process model:** one binary. As CLI or library, one process. As a server, `serve --role gateway | worker | standby` from the same binary, with sites assigned to workers by rendezvous hashing and a standby taking over through leases with fencing (`docs/architecture.md:73-77`; `PSc:pagesift-cluster/src/lib.rs:1-14`) [docs].
- **Threads:** a Tokio multi-thread runtime whose workers are bound to their NUMA node's CPU set only when the machine has several nodes (`PSc:pagesift/src/util.rs:138-176`); a **resident CPU pool, one OS thread per core**, for every parse, extraction, decompression and cache codec (`PSc:pagesift-flow/src/cpu.rs`; `PSc:pagesift-engine/src/engine/cpu.rs:32-47`); an optional browser pool [code].
- **Main types:** `Scraper` (the engine: policy, fetcher, planner, store, hooks, browser pools); `Policy` (robots cache, `RateLimiter`, `Backoff`, egress pool; `PSc:pagesift-policy/src/policy.rs:265-280`); `Fetcher` (its own hyper-based client); `Tiered` (the crawl's queue) and `Learner` (what one crawl learns); `Store` (an append-only segmented log with a hash index in memory); `CrawlSink` (where pages go, and whether the frontier is persisted) [code].
- **Concurrency of a crawl:** one future per crawl owns the seen set, the queue, the learner and the retry list as local variables. **Pages are futures in a `FuturesUnordered` polled by that future, not spawned tasks** (`PSc:pagesift-engine/src/crawl/runner/mod.rs:125, :163-166, :171`). In flight is bounded by `self.concurrency()` (the limiter's global target, cold start 64, moved by a Universal Scalability Law fit) and by the caller's `maxConcurrency` (`:135`; `PSc:pagesift-engine/src/engine/scraper.rs:345-350`). Per host: an in-memory table under a `std::sync::Mutex`, a `tokio::sync::Mutex<Option<Instant>>` per host for the interval, a gradient controller for the host's concurrency (`PSc:pagesift-policy/src/limiter.rs:1-12, :156-160, :217-220`) [code].
- **State:** memory. Durable only when a store is configured: the result cache, selector memory, and, for server jobs, the job's frontier and results (§P3). A crash of a CLI or library crawl loses the crawl; `CrawlSink::resume` and `tracks_frontier` default to "no" and the CLI's sink does not override them (`PSc:pagesift-api/src/engine.rs:250-259`; `PSc:pagesift/src/cli.rs:77-130`) [code].
- **Extension:** in-process hooks at four points (request, response, document, sink) and declarative `[[rules]]` compiled into the same chain (`PSc:pagesift-engine/src/engine/hooked.rs:1-56`); settings in `pagesift.toml`, flags and a few environment variables. No Cargo features on the crawl path that I found: a capability is a setting or an optional run-time component (a browser, a GPU, a model) [code].

## P3. One page end to end (breadth-first crawl, HTTP engine)

1. **Driver** (`crawl_bfs`, `runner/mod.rs:130-170`). While in flight is under the target: a due retry, else `queue.pop(&learner, allow_low, busy)`, which rotates over hosts and skips a host already at its per-host concurrency (`:143-146`; `PSc:pagesift-frontier/src/frontier/mod.rs:73-110`). A rewrite rule learned since the URL was queued is applied and the seen set checked again (`:149-153`). The page's future is pushed into `inflight`. **No hand-off.**
2. `crawl_attempt` (`:29-51`): wait out a host cooldown, take a slot of the adaptive gate, call `scrape_audited`.
3. The single-page path, the same one a `scrape` takes: hooks (`hooked.rs:11-18`), then `scrape_cached` (`engine/cache.rs:6`). With a store, the cache lookup and its decode are one CPU task (`:30-48`). **Hand-off to a CPU worker and back, only with a cache.**
4. `fetch_and_extract_via` (`engine/fetch.rs:6`) → `Policy::fetch_held_via` (`policy.rs:422-471`): the URL checked against the SSRF policy (`:442`), the host's cooldown (`:444`), robots.txt from a per-origin cache (`:445-448`), `limiter.acquire(host, crawl_delay)` (`:449`), then the fetch with a guard on each redirect hop (`:453`). The response and **the permit** come back together.
5. **The fetch** is pagesift's own client on hyper: fixed 16 KiB reads, the body handed on as it is read, HTTP/1 idle connections capped per host, one shared HTTP/2 connection per host (`PSc:pagesift-net/src/client/mod.rs:1-7, :54`).
6. Content sniffing sends Office files, images, PDFs and JSON elsewhere (`fetch.rs:162-236`).
7. **Extraction, one CPU task** (`PSc:pagesift-engine/src/engine/http_extract.rs:33-65`): charset decoding (`take_text_job`, `PSc:pagesift-net/src/fetch/types.rs:367-372`), the DOM, main content, Markdown and links, with a thread-local `ProcessWorkspace` the worker keeps between pages (`engine/cpu.rs:25-30`). **Hand-off: runtime → CPU worker → `oneshot` back** (`cpu.rs:301-322`). Under `auto` a browser render may be started beside it when the learned probability and the browser's shadow price say so, and the two race (`fetch.rs:256-311`).
8. **The permit is held until extraction ends:** "downloaded pages awaiting extraction never exceed the global concurrency; memory does not pile up when the machine is busy" (`fetch.rs:78`, my translation).
9. With a store, encode and cache write are a second CPU task (`cache.rs:103-112`).
10. **Back in the driver** (`runner/mod.rs:171-285`): host counts; `retries.offer` (a failed page goes to a retry list with its due time, not slept in place, `:26-28, :188`); `note_duplicate` feeds the page's Markdown to the learner (`:199, :395-409`); per link: `candidate` (clean tracking parameters and session IDs, apply learned rewrites, skip binaries and pathological paths; `crawl/mod.rs:111-126`), `seen_hash`, scope, the page limit, `queue.push` (`:230-258`).
11. **Delivery:** `sink.enqueued(fresh)` then `sink.page(doc)` (`:270-280`). For a server job with a store these are **two durable appends**: each new URL pushed to the list `job/<id>/frontier` in one store transaction on Tokio's blocking pool (`PSc:pagesift-api/src/jobs/sink.rs:443-469`), and the page appended with its completion marker "in ONE CRC-protected log record" (`PSc:pagesift-api/src/jobs/store.rs:45-53`). The store fsyncs by policy, by default at most once a second (`PSc:pagesift-store/src/lib.rs:48-58, :89`). For the CLI: one file per page. For a library caller: the caller's sink.

Count: one cross-thread round trip per page (the extraction), none for scheduling, no lock of the crawl's own on its frontier; with a store, two more CPU tasks and two blocking-pool appends.

## P4. What makes it fast or lean; weak points

**Structure, with evidence [code unless marked]**

1. **A resident CPU pool replaces "semaphore plus `spawn_blocking`".** One thread per core, a local queue per worker, idle workers steal from the tail of neighbours in the same NUMA node first, each `Slot` aligned to 128 bytes, workers park and are woken one at a time, no global lock (`cpu.rs:1-25, :52-64, :87-123`). In flight plus queued is capped at twice the workers; a caller that cannot get a place waits asynchronously, and a fire-and-forget job runs inline (`:8-11, :228, :326-338`). Its header gives the reason: blocking-pool threads each hold a malloc arena and start with cold thread-local buffers; fixed workers keep the parse buffers warm.
2. **An arena DOM and a workspace per worker.** All nodes in one `Vec` with `u32` links; text and attribute values are spans into the source string or a decode buffer (`PSc:pagesift-html/src/dom.rs:1-56`).
3. **Its own allocator.** The binary's `#[global_allocator]` is `SmallCache`: 16 size classes up to 512 bytes, a lock-free free list per thread and class, batches of 32 moved to a global pool sharded by NUMA node, the thread cache capped at the thread's share of L2 (`PSc:pagesift-sys/src/alloc.rs:1-29`; `PSc:pagesift/src/main.rs:25-27`). `tune_allocator` fixes glibc's `M_MMAP_THRESHOLD` at 256 KiB so page-sized buffers return to the system at once, and sets `M_ARENA_MAX` to one arena per four CPUs, at least four (`PSc:pagesift-sys/src/lib.rs:13-52`). Its comment: a local 20-site crawl's peak RSS fell from 188 MB to about 75 MB for about 8 % more CPU [claim].
4. **Its own HTTP client "for memory".** hyper's HTTP/1 read buffer grows to about 400 KB per connection and stays with a pooled connection; "with a few hundred sites crawled concurrently, idle connections' buffers were 40 % of the heap; reqwest does not expose this parameter" (`client/mod.rs:3-6`, my translation) [claim in a comment].
5. **A frontier bounded by the page limit.** URLs found once `scheduled + queue.len()` reached `limit` are neither queued nor remembered, so memory does not grow with discovered links (`runner/mod.rs:59-61, :239-251`). The seen set holds 8-byte hashes (`crawl/mod.rs:91-99`).
6. **One owner, no lock, no task per page** for the crawl's own state (step 1).
7. **Limits that are measured:** global concurrency from a USL fit, per-host concurrency from a latency gradient, the extra interval after a 429 found by bisection between the last refused and the last accepted interval, and, in the query-focused crawl, a host declared dead by a sequential probability ratio test (`limiter.rs:1-12, :57-70`; `runner/mod.rs:329-385`; `runner/focused.rs:63`).
8. **A crawl that wastes fewer requests:** URL cleaning from fixed lists; rewrite rules learned from pairs of pages with identical text and confirmed twice (`index.html`, `?print=1`, a repeated path segment); URL templates that keep returning duplicates are demoted behind normal URLs, not dropped; per-host queues served in rotation (`frontier/mod.rs:1-22, :31-41`; `frontier/learn.rs:1-22`).

**Weak points its own code and documents show**

- **The duplicate check is probabilistic:** a 64-bit hash; "the probability of one collision among a million URLs is about 3×10⁻⁸" (`crawl/mod.rs:91-92`) [code].
- **A crawl's async work is one task.** Every page future of one crawl is polled by the crawl's future (step 1), so one crawl's scheduling, link filtering and response handling outside the CPU pool run on one runtime thread at a time. The crawl benchmark runs 200 crawls, one per site, so it does not show this [code].
- **Resume exists only for server jobs,** at least once (§P6), and what a crawl learned (rewrite rules, template statistics) is rebuilt, not restored: `Learner::default()` on every start (`runner/mod.rs:64`) [code].
- **Politeness is per host string, in one process:** `host_inflight` is keyed by `url.host_str()` (`runner/mod.rs:305-307`), the limiter by host (`policy.rs:443-449`); two processes share nothing unless a gateway routes a site to one worker [code].
- **Its own "Still behind" list** (`README.md:217-222`): the wild crawl takes 16.1 s against Spider's 1.4 s; 47.5 pages/s against Spider's 156.6 on a single-host replay, which its note attributes to its default 1 s interval per host [claim].
- **Three places for one concern:** in-flight counts per host are kept by the crawl loop, by the limiter and by the connection controller (`runner/mod.rs:69`; `limiter.rs:131-160`; `PSc:pagesift-net/src/host_connections.rs:29-45`) [code].
- **A long single-page path:** eight nested functions before the fetch (step 3), several cloning `ScrapeOptions` to add a format (`scraper.rs:459, :549`; `cache.rs:16-19`) [code].

## P5. Its performance claims against Spider, exactly

All [claim]. What the repository says, by file:

| Where | Claim | Date it gives |
|---|---|---|
| `docs/benchmarks.md:232-245` (§6) | wide, 200 sites × 100 pages: pagesift **3,500–4,400 pages/s, 280–316 MB**; Spider 2,000–2,700 pages/s, 5.5 GB. huge, 1,000 × 50: pagesift ~3,300 pages/s, ~390 MB; Spider "> 9.5 GB (stopped by the memory watchdog)" | 2026-10-21 (per the README) |
| `README.md:195` | "Crawl, 200 sites × 100 pages: 218 MB; spider 5,500 MB; ×25.2" | Spider 2026-10-21 |
| `benchmarks/history/1.1/results/final/new/report.md:141-143` | wide throughput: pagesift 1.1 **2,244.6**, Spider 2,700.0, ×0.83, marked "behind"; peak memory 218.3 against 5,500; huge: 2,120.9, "no completed rival run" | pagesift 2026-11-04; Spider "recorded … not re-run" (`docs/benchmarks.md:8`) |
| `README.md:217-222` | "Still behind": wild fast run 16.1 s against Spider 1.4 s (Spider covering about half the pages); single-host replay 47.5 against 156.6 pages/s | 2026-11-04 |
| `docs/benchmarks.md:264-285` (§7, wild web) | coverage 0.74–0.77 against Spider 0.31–0.47; memory 79 MB against 391 MB (fast), 78 against 701 (polite) | 2026-10-21 |

So at this tag the repository claims a **memory** lead over Spider on its crawl scenarios, an **older throughput lead** in `docs/benchmarks.md` §6, and, in its newest report, that its current version is **behind Spider's recorded throughput** on the same scenario. The raw result lines I found for `wide/spider` record 2,090.8 pages/s at 4,088.9 MB PSS (`benchmarks/common/fresh/results/2026-10-22/crawl.jsonl`) and 1,976.0 pages/s at 4,297.9 MB (`…/results/0.30.0/crawl.jsonl`); the same files have pagesift at 3,890.9 pages/s, 217.7 MB and at 2,445.6 pages/s, 233.6 MB. A raw line for the 5.5 GB figure: not found.

**How the harness measures** [code]:

- **Sites:** one local `origin` process serves `s{i}.localhost` on one port, bodies from a corpus of real pages, each page rewritten to link to three others and the start page, 10 ms added latency, robots.txt allowing everything (`benchmarks/crawl/README.md:15-24`).
- **Throughput:** pages the origin served during the run divided by wall time, read from the origin's `/__served` counter, the same count for every tool (`measure.py:83-92, :127-135`).
- **Memory:** `measure.py` starts the tool under `systemd-run --user --scope` with `MemoryMax` and no swap, then every 50 ms walks `/proc` for the tool's process tree, sums `Pss:` from each `/proc/<pid>/smaps_rollup`, and keeps the peak; it also keeps the peak of summed RSS (`:15-24, :99-123`). A run over the limit or over 600 s is killed and still reports a rate.
- **pagesift's side** (`crates/pagesift/examples/crawl_bench.rs`): one shared `Scraper`, one `crawl()` per site, all concurrent; `sitemap: skip`, Markdown output, HTTP engine, interval 0 and per-host concurrency 8 in `wide`; private networks allowed. Its global allocator is a counting wrapper over the system allocator, not `SmallCache`; it calls `tune_allocator()` (`:42-98, :110`).
- **Spider's side** (`benchmarks/crawl/src/bin/spider_crawl.rs`): Spider 2.53.9 built with `default-features = false` and features `sync`, `encoding`, `time` (`benchmarks/crawl/Cargo.toml:15`), so without `disk` or `balance`; **one `Website` per site, all 200 (or 1,000) started together** in one process; each with `subscribe(256)` and a task converting every page to Markdown with `spider_transformations` (`main_content: true`); robots.txt on; `with_concurrency_limit(8)` per `Website`.
- **Machine:** Intel Core i7-10700 (8 cores, 16 threads), 15 GB RAM, NVMe (`report.md:3`). Number of runs behind each range: not said. Tools run one after another, each with all cores (`run_all.sh:7-8`).

What it measures, then, is many small concurrent single-site crawls with Markdown conversion, both tools forced to per-host concurrency 8, on loopback. It does not measure one large crawl, nor Spider's `crawl()` alone without a conversion subscriber.

## P6. What a kill loses [code]

CLI and library crawls lose everything. A server job resumes from `job/<id>/frontier` minus its done set (`jobs/store.rs:239-263`): a page in flight at the kill is fetched again; appends since the last fsync (up to 1 s by default) survive a process kill but not a power cut (`pagesift-store/src/lib.rs:53-55`); learned rules are lost. Q2 has the other three promises.

---

# O. OpenSpider

## O1. Identity

`wojcikdominik/openspider`, tag v1.0.0-beta.3, commit `2e899dc9`, 2026-11-08. Version 1.0.0-beta.3, Apache-2.0, Rust edition 2021. Size: 217,680 lines under `crates/*/src` in 17 crates (`os-engine` 19,580, `os-store` 12,130, `os-fetch` 7,752, `os-parse` 15,206, `os-app` 41,142, `os-analyze` 30,001), plus a Tauri and React desktop app. It says it is an "open-source website crawler and technical SEO auditor – built for AI agents and humans alike" (`README.md:5-6`). Its job is to crawl one site and audit it, not to extract content.

## O2. How it is built

- **Process model:** one process (CLI, or the desktop app's core); optional Chromium children for rendering. One crawl is one control loop task, worker tasks in a `JoinSet`, **one writer OS thread** that owns the SQLite connection, and optionally one checkpointer thread with its own connection (`OS:os-engine/src/crawl.rs:1-16`; `OS:os-engine/src/writer_thread.rs:1-6, :310`; `OS:os-store/src/checkpointer.rs:3-6`) [code].
- **Main types:** `Core` (seen set, queue, counters, redirect graph) behind one `std::sync::Mutex`; `SeenSet`; `Frontier` (the queue with a RAM window); `WriterThread` and the `CrawlSink` trait (`SqliteSink`); `Shared<F: Fetch>`; `RobotsGate`; `CrawlHandle` [code].
- **Concurrency:** the control loop keeps `speed.threads` workers running (default 5, live-adjustable to 200; `OS:os-model/src/config.rs:388-410`; `crawl.rs:49`), lowered by a memory guard that samples RSS every second (`crawl.rs:1016-1022`). Workers talk to the writer through a **bounded channel of 1,024 messages** and a **shared byte gate of 24 MiB** that is taken before a fetch (`writer_thread.rs:61-97`). One unbounded channel: URLs added from outside (`OS:os-engine/src/worker.rs:61`) [code].
- **State:** "disk-first": every crawl is one SQLite file (`.ospider`, WAL) (`docs/ARCHITECTURE.md:10`). In memory: the seen set (16 bytes per URL in arrays indexed by URL ID plus a 4-byte slot in an open-addressing table; `OS:os-engine/src/seen.rs:1-12`) and a window of the 10,000 queue entries with the smallest keys; the rest of the queue is only in the file's `queue` table (`OS:os-engine/src/queue.rs:1-12, :55`) [code].
- **Extension:** none for third parties. `EngineDeps` injects the fetcher, the clock, a sink factory and an `on_finished` hook (`ARCHITECTURE.md:135`). Settings and storage profiles; an MCP server with tool classes `read`, `crawl`, `write`, `cost`, only `read` on by default (`README.md:45`) [docs].

## O3. One page end to end

1. **Control loop** (`crawl.rs:937-972`): under the core lock, `try_pop` takes the smallest `(priority, depth, seq)` and reserves the URL limit; `set.spawn(worker::process(…))`. **Hand-off 1.**
2. **Worker** (`worker.rs:149`; its header lists the steps, `:3-14`): robots.txt through `RobotsGate` (a wait requeues the item, `:189-245`); the cookie jar (`:249`); the fetch through `os-fetch` on reqwest (`:253`).
3. **Parse:** an internal HTML page is parsed to a tree with html5ever through `scraper`, in the worker's task when the body is under 1 MiB, on Tokio's blocking pool otherwise (`:52, :1102-1108`). The tree lives only while the page is processed (`ARCHITECTURE.md:11`).
4. **Discovery, under the core lock** (`:1585-1596, :1778`): the worker first reserves a channel place under the byte gate; then, holding the lock, decides each target, looks it up in the seen set, gives a new URL its ID and queues it, and sends the "new URLs" message through the reserved place **while still holding the lock**, so no other worker's page can reach the writer before the row of the URL it refers to (`worker.rs:16-18`; `OS:os-engine/src/frontier.rs:9-12`).
5. **The page's write model** goes to the writer (`:360`). **Hand-off 2: worker → writer thread.** At most two messages a page.
6. **Writer thread** (`writer_thread.rs:11-31`): it groups messages into one transaction. Normally it writes at 200 pages or 100 ms after the batch's first message. When the channel was not empty during the last write, it keeps collecting up to 4,000 pages, 8 MiB of payload or 500 ms (`:47-73`). One `sink.write(batch)` is one SQLite transaction (`:677`; `OS:os-store/src/sink.rs:10-11`): new `urls` rows, the page's row and child rows, `links`, counters, and the queue's pushes and pops. **Durable write: a WAL append, not synced:** the default profile runs `synchronous = NORMAL` during the crawl (`OS:os-store/src/profile.rs:3-7`); the last batch of a pause or an end is written at `FULL` (`sink.rs:16-20`).
7. The worker ends; the loop is notified (`crawl.rs:1002-1003`). A worker's panic fails the crawl (`:1004-1008`).

Count: two hand-offs a page, one short critical section for the pop and one for discovery, a share of one group commit, no fsync until the crawl pauses or ends.

## O4. What makes it fast or lean; weak points

**Structure [code unless marked]**

1. **Decisions in memory, records to one writer, in groups.** The duplicate decision is a lookup under one lock; the file is written by one thread in transactions of 200 to 4,000 pages. Its header reports that a commit's cost in dirtied index pages barely grows with batch size: 1,000 pages a commit against 200 took 42 % less writer time, 5,000 took 71 % less (`writer_thread.rs:20-25`) [claim].
2. **A stated bound on what a kill loses:** channel plus largest batch plus fetches in flight, "8 + 1,024 + 4,000 = 5,032 pages" with 8 threads (`:27-31`); measured at 1 million URLs: at most 1,492 repeated fetches per kill (`:95-97`) [claim].
3. **Backpressure in bytes, before the fetch** (`IN_FLIGHT_BYTES`, `:61-69`): fetched bodies and unwritten results count against one budget.
4. **A compact seen set:** struct-of-arrays indexed by the sequential URL ID, a 64-bit key and an independent 32-bit fingerprint, an overflow set holding the full address for a true key collision; its header records that a `HashMap` cost 24 bytes plus control byte per entry and that 256 sub-tables fragmented the allocator (`seen.rs:1-22`).
5. **A queue with a RAM window:** entries beyond twice the window leave memory once the writer has flushed them (a watermark on `seq`), and a background job reloads the next block through an index when the window is half empty (`queue.rs:5-21`).
6. **Indexes that hurt are not maintained during the crawl:** the `links_target` index is dropped when the writer opens the file and built sorted in the last batch's transaction; five text indexes on `urls` are left out of large files (`ARCHITECTURE.md:43-57`) [docs].
7. **WAL handling sized to the file:** the checkpoint threshold grows with the file between 256 and 512 MiB; a background thread can run `PASSIVE` checkpoints so the writer never waits (`profile.rs:11-22, :42-52`).

**Weak points its own text shows**

- **Its README states two different figures** for one million URLs: "about 4.5 minutes at ~3,600 URLs/s with under 0.5 GB RAM" (`README.md:46`) and "12 min 51 s, ~1,300 URLs/s, ~1.05 GB" (`:84`) [claim].
- **Every discovery of every worker serializes on one mutex,** with a channel send inside it (step 4).
- **The seen set grows without a bound** other than the memory guard, which throttles and then pauses the crawl (`crawl.rs:1016-1022`).
- **The duplicate check in memory is probabilistic at 96 bits;** "a check against the database per hit is omitted, SQLite's `UNIQUE` stays the truth" (`seen.rs:17-18`).
- **The order is strictly `(priority, depth, seq)`** (`frontier.rs:3-5`): no rotation between hosts.
- **Parsing under 1 MiB runs on runtime threads** (step 3), a full html5ever tree per page.

## O5. Its performance claims

All [claim], `README.md:75-108`. Measured 2026-11-04, Mac mini M2, 16 GB, release CLI 1.0.0-beta.2, a synthetic local site with 30 links per page, default settings (5 threads), time from start until the crawl is saved and the URL table exported, memory as peak RSS: 100,000 URLs in 48 s (median of 3), about 2,080 URLs/s, 0.85 GB; 1,000,000 URLs in 12 min 51 s, about 1,300 URLs/s, about 1.05 GB. "10 of 10 hard kills during a crawl resumed cleanly" (development build, October 2026). Against "a widely used commercial desktop SEO crawler", unnamed: 48 s against 333 s, 0.85 GB against 2.28 GB. Its harness is `os-loadtest` with the `os-testsite` fixture server; its own requirement is at least 500 URLs/s over the whole 1-million crawl with 8 threads (`docs/spec/07-performance.md:19`). It compares with no open-source crawler.

## O6. How it writes the crawl file, and what a kill loses [code]

- **Per URL?** No. Per group: one transaction for 200 to 4,000 pages, including the frontier's own pushes and pops.
- **Synced?** Not during the crawl in the default profile (`NORMAL` in WAL mode; `OFF` in "maximum speed"); `FULL` for the end batch.
- **A process kill** loses the messages in the channel, the batch being collected and the pages in flight: their queue rows were never popped in the file, so a resume fetches them again. Resume rebuilds the seen set from every row of `urls`, loads only the queue's window, restores counters, the redirect graph and sitemaps, and answers robots.txt for known origins from the file so no robots.txt is fetched twice (`OS:os-engine/src/resume.rs:1-25`).
- **A power cut** can additionally lose commits since the last checkpoint, by SQLite's `NORMAL` semantics; the repository does not discuss it: not found.

---

# B. crawlberg

## B1. Identity

`xberg-io/crawlberg`, tag v1.13.0 (the clone's head is tagged `packages/go/v1.13.0`), commit `abbe5965`, 2026-11-06. Version 1.13.0 (`Cargo.toml`; the review's manifest file lists 0.0.0), MIT, Rust edition 2024. Size: 185,831 lines under `crates/*/src`; the core crate `crawlberg` is 113,402, of which `ssrf_intercept.rs` alone is 14,199. It says: "Turn any website into clean, structured data" (`README.md`). "Managed extras like proxy pools, tuned bot-evasion, authenticated sessions, scheduling, and billing live in xberg-enterprise" [docs], which is not in the repository.

## B2. How it is built

- **A library with seven infrastructure traits,** each with a working default: `Frontier`, `RateLimiter`, `CrawlStore`, `EventEmitter`, `CrawlStrategy`, `ContentFilter`, `CrawlCache`; defaults `InMemoryFrontier`, `PerDomainThrottle`, `NoopStore`, `NoopEmitter`, `BfsStrategy`, `NoopFilter`, `NoopCache` (`CBr:adrs/0003-…md`). Request and response middleware is a Tower service stack (`CB:tower/`). Its ADR names the cost: "the engine calls each concern through `dyn` dispatch" [docs].
- **Loop:** one driver future with a `JoinSet` and a `Semaphore` of `max_concurrent` (default 10; `CB:engine/batch.rs:19`; `CB:engine/crawl_loop.rs:1034-1060`). It keeps a **selection window** of at most `max_concurrent` entries popped from the frontier, lets the strategy pick from the window, and gives unprocessed entries back to the frontier on every exit path "so a persistent or distributed frontier does not lose the work" (`:501-546`) [code].
- **Default frontier:** `Mutex<VecDeque<FrontierEntry>>` and `Mutex<AHashSet<String>>` (`CB:defaults/frontier.rs:39-42`): exact, in memory, unbounded. Every frontier call is an `async_trait` call [code].
- **State:** memory. `NoopStore` stores nothing (`CB:defaults/store.rs:14-27`); a crash loses the crawl [code].
- **HTTP:** reqwest 0.13; HTML through `tl` and html5ever; Markdown through `html-to-markdown-rs`, always on (`CBr:Cargo.toml:77-131`; ADR 0004). Browser: a vendored fork of chromiumoxide (`Cargo.toml:53`).

## B3. One page end to end (read in part)

1. Driver: refill the window with `pop_batch_excluding_hosts(wanted, blocked_hosts)`, falling back to `pop_batch` for a frontier without host-aware selection (`crawl_loop.rs:473-499`); the strategy selects (`:669-673`); robots and path filters (`:680`); the page budget (`:684`); a host turn; `join_set.spawn` holding a semaphore permit (`:696-712`). **Hand-off 1.**
2. Task: the redirect cursor and the fetch (`perform_hop`, `:1117`), through the Tower stack; WAF classification and escalation to a browser by the dispatch profile.
3. Extraction on Tokio's blocking pool: `spawn_blocking(blocking_extract_page)` (`:1208`). **Hand-off 2.**
4. Driver: `absorb_hop_result` (`:819`): link discovery, `mark_seen` or `claim`, `push`; store and events through their traits.

## B4. Strengths, weak points, claims

- **Strength:** every infrastructure concern can be replaced without touching the loop, and the loop is written against the weakest frontier (a short batch is the emptiness signal, `is_empty` is asked once before ending, `:571-582`) [code].
- **Weak points:** the default configuration has `respect_robots_txt: false` (`CB:types/config.rs:527`) while the README says "robots and sitemaps are respected"; `pop_excluding_hosts` parses the URL of each queued entry it walks and removes from the middle of a `VecDeque` (`defaults/frontier.rs:12-27`); per-page frontier traffic is several awaited `dyn` calls, each taking a mutex [code].
- **Performance claims:** none in its README. `tools/benchmark-harness` has one adapter, `native` (crawlberg itself), samples the process tree's RSS, virtual memory and CPU with `sysinfo`, and scores extraction quality (`CBr:tools/benchmark-harness/src/{adapters,monitoring.rs:1-5}`). It measures against no other crawler.

---

# Q. The brief's questions

## Q1. Each loop in ten lines

**crawlee-rs.** (1) The frontier belongs to a `RequestManager` behind a trait. (2) One loop task asks "may a task start" and "is a request ready". (3) Tasks are bounded by the autoscaled `desired` concurrency. (4) Each task fetches its own next request from the manager. (5) It fetches the page and runs the user's handler in the same task. (6) A DOM is parsed lazily on the blocking pool; links are streamed in the task. (7) Enqueues go to the manager at once. (8) Dataset and key-value writes are journaled and committed after the handler. (9) Then the request is marked handled. (10) On disk: one file per request, per Dataset item and per record, through an external crate.

**pagesift.** (1) The crawl's future owns the seen set, the per-host queues, the learner and the retry list. (2) No task per page: page futures in one `FuturesUnordered`. (3) Bounded by the global target (USL), per-host concurrency and interval, and the page limit. (4) Each page future passes robots, the limiter and the fetch, keeping its permit. (5) Decode, DOM, main content, Markdown and links run as one job on a resident per-core CPU pool. (6) The document returns to the crawl's future by `await`. (7) There, links are cleaned, rewritten by learned rules, hashed and queued, or dropped once the limit is reached. (8) Failures go to a retry list. (9) The page goes to a `CrawlSink`. (10) On disk: nothing, or for a server job two log appends a page, fsynced at most once a second.

**OpenSpider.** (1) `Core` (seen set, queue, counters) sits behind one mutex. (2) A control loop pops under the lock and spawns a worker task. (3) Bounded by `threads` (5), a memory guard and a 24 MiB byte gate. (4) The worker checks robots, fetches and parses a tree in its own task (blocking pool from 1 MiB). (5) Under the lock it decides every target and assigns IDs. (6) It sends "new URLs" then the page to the writer thread over a bounded channel. (7) The writer groups 200 to 4,000 pages into one transaction. (8) The queue's rows ride in the same transaction. (9) No sync until the end batch. (10) On disk: everything, a group at a time.

**crawlberg.** (1) The frontier is a trait object; the driver holds a window of popped entries. (2) One driver future, a `JoinSet` and a semaphore. (3) Bounded by `max_concurrent` (10), host turns and a page budget. (4) A task fetches through a Tower stack. (5) Extraction runs on the blocking pool. (6) The result returns through the `JoinSet`. (7) The driver discovers links and pushes them through the trait. (8) Unprocessed window entries go back to the frontier on exit. (9) Pages go to a store and an emitter, both no-ops by default. (10) On disk: nothing by default.

## Q2. What each gives up that Goodfetch promises

| | Exact resume after a kill | Per-domain Politeness | Exact duplicate check | Main content |
|---|---|---|---|---|
| crawlee-rs | partial: the queue is on disk and a queue opened by a single process reclaims in-progress requests of a crashed run (`file_system.rs:66-75`); a request in flight is processed again, and its Dataset items can be pushed twice | no cap per domain; a delay only when asked (`same_domain_delay`, zero by default) | the backend keys by SHA-256 of the unique key (`request.rs:406-412`); the cache in front of it answers from 63-bit fingerprints | no |
| pagesift | server jobs only, at least once | per host, in one process | no: 64-bit hash | yes |
| OpenSpider | yes, with up to about 5,000 pages fetched twice | per host, optional cap, strict BFS order | 96-bit in memory, `UNIQUE` in the file | not its purpose |
| crawlberg | no | per-domain throttle in one process | yes, full strings in memory | "fit-content" Markdown [docs] |

## Q3. Designs not in Spider (as `SP` reports it) that make a crawler faster or leaner

Scrapy and Crawlee were not read here.

1. **A resident per-core CPU pool with local queues and NUMA-local stealing, bounded at twice the workers, with thread-local parse buffers** (pagesift, `cpu.rs`). Spider parses in the fetch task and has no CPU pool (`SP` §4).
2. **A shipped global allocator for small objects plus fixed glibc thresholds** (pagesift, `pagesift-sys`). Spider's README recommends a custom allocator without shipping one (`SP` §5).
3. **An HTTP client written to cap per-connection buffers at 16 KiB** (pagesift, `client/mod.rs`).
4. **An arena DOM with spans into the source** reused per worker (pagesift, `pagesift-html`).
5. **A frontier bounded by the page limit**, with demoted entries evicted first (pagesift). Spider's pending set has no bound (`SP` weak point 6).
6. **The admission permit kept through extraction** to bound pages downloaded but not yet extracted (pagesift, `fetch.rs:78`).
7. **Limits fitted at run time** (USL, latency gradient, bisection after 429, a sequential test for a dead host) in place of fixed numbers (pagesift).
8. **URL rewrite rules learned from duplicate pages and template demotion** (pagesift; its header cites the DUST paper and Heritrix for the fixed rules, Scrapy and Heritrix for per-host queues).
9. **A struct-of-arrays seen set of 20 bytes per URL keyed by sequential ID** with an independent fingerprint and an overflow set (OpenSpider).
10. **A queue that keeps a fixed window in RAM and the rest in the crawl file,** made safe by a flush watermark (OpenSpider).
11. **Group commits whose size grows under backlog, a byte gate before the fetch, indexes built at the end, WAL thresholds that grow with the file** (OpenSpider).
12. **A direct-mapped fingerprint cache in front of an exact store** (crawlee-rs).
13. **A selection window between the frontier and the strategy,** returned on exit (crawlberg).

Not found in any of the four: `io_uring`, a thread-per-core runtime (pagesift binds runtime workers to NUMA node sets only on multi-node machines and reports that pinning each worker to one core cost 33.9 % on a 192-vCPU machine, `util.rs:157-160` [claim]), a lock-free seen set (pagesift's needs no lock because one future owns it; the other three use a mutex).

---

# F. Feature checklist

## F1. pagesift and OpenSpider

| Feature | pagesift | OpenSpider |
|---|---|---|
| Resume after a clean stop | **partial:** server jobs resume after a restart (`jobs/store.rs:239-263`); CLI and library: no | **yes:** pause and stop keep the queue in the file (`crawl.rs:13-16`) |
| Resume after a kill, every page still crawled once | **partial:** server jobs, pages in flight fetched again (`runner/mod.rs:78-94`) | **partial:** resumes; unwritten pages fetched again, bounded (`writer_thread.rs:27-31`); "10 of 10" [claim] |
| Where the frontier and seen set live; what bounds memory | the crawl future; bounded by `limit`; 8 bytes per seen URL (`runner/mod.rs:59-63`) | seen set in RAM, 20 bytes per URL, unbounded; queue window 10,000 plus the file (`seen.rs:1-12`; `queue.rs:55`) |
| Exact duplicate check | **no** (`crawl/mod.rs:91-99`); content duplicates by full text | **partial:** 96 bits in RAM, `UNIQUE(url)` in the file (`seen.rs:13-18`) |
| URL normalization; learned or configurable rules; trap detection | fragment, sorted query, `www.` folded, tracking and session parameters; **learned rewrite rules; template demotion; pathological-path skip** (`crawl/mod.rs:68-89`; `frontier/mod.rs:1-22`) | normalization, rewriting, include and exclude in `os-url` (`ARCHITECTURE.md:19`) [docs]; learned rules, traps: not found |
| robots.txt by default; Crawl-delay | **yes; yes** (`policy.rs:41-43, :445-448`) | **yes** (`os-model/src/config.rs:466`); Crawl-delay in `host_pace.rs:1` |
| Per-domain concurrency and delay; defaults | per host: interval 1 s, concurrency 2; global 64 at cold start (`limiter.rs:43-55`) | threads 5; `max_per_host` and `max_urls_per_sec` unset (`config.rs:407-410`) |
| Politeness shared across processes or machines | **partial:** a gateway sends one site to one worker (`architecture.md:75`) [docs] | not found |
| Adaptive throttling, 429, Retry-After | **yes:** bisection of the interval, Retry-After, host backoff (`limiter.rs:57-70`; `policy.rs:469`) | **yes:** "adaptive throttling and AIMD" (`host_pace.rs:1`), read by header only |
| Fair scheduling across domains | **yes:** per-host queues in rotation, busy hosts skipped (`frontier/mod.rs:31-41`) | **no:** `(priority, depth, seq)` (`frontier.rs:3-5`) |
| Retries; what a failed handler repeats | up to 2, 4 for the seed, from a retry list (`crawl/mod.rs:51-66`); no handler | requeue on waits (`worker.rs:189-245`); robots retries 2 (`config.rs:468`); no handler |
| HTTP and browser in one crawl; automatic choice | **yes:** learned per path family, a speculative render raced with extraction (`fetch.rs:26-34, :256-311`) | rendering mode per crawl (`os-render`) [docs]; automatic choice: not found |
| Headless browsers | Lightpanda, moli, Chrome through its own CDP client (`README.md:286`) [docs] | Chromium through chromiumoxide 0.9 (`Cargo.toml:131`) |
| TLS and HTTP fingerprint impersonation | **yes, opt-in:** `--browser-fingerprint chrome` (`main.rs:51-53`; `pagesift-net/src/fingerprint/`) | not found |
| Stealth, CAPTCHA, challenges | automation-marker removal, "challenge settle"; CAPTCHAs "reported as needing a human and are not solved" (`architecture.md:18, :44`) [docs] | not found |
| Proxy rotation, session pool, sticky sessions | named egresses with a pool that switches once on a block; identity and session leases (`egress_route.rs:1-7`; `pagesift-policy/src/{identity_pool,session_pool}.rs`) | proxy (spec CRAWL-122) [docs]; rotation, pool: not found |
| Ad and tracker blocking; consent | host lists in the browser path, `blockAds` (`pagesift-cdp/src/guard.rs:380-440`); consent: not found | not found |
| Main content; Markdown | **yes; yes** (`pagesift-content`) | content area for SEO analysis; Markdown: not found |
| Structured extraction by CSS or XPath; by a model | CSS selectors relocated when a site changes; a schema written once by the caller's model; LLM JSON (`structured.rs:91-102`; `scraper.rs:581-598`) | Custom Extraction tab [docs]; by a model: planned after 1.0 (`README.md` roadmap) |
| Sitemaps; feeds; revisit | yes (`crawl/mod.rs:38-49`); feeds (`engine/feed.rs`); monitors on a schedule (`docs/monitor.md`) | sitemaps yes (`os-engine/src/sitemaps.rs`); feeds: not found; scheduled crawls and a compare mode |
| Scope, depth, budgets, limits | scope, include and exclude, depth, `limit`, per-crawl delay (`crawl/mod.rs:241-256`) | scope, include and exclude, `max_urls`, page size limit (`frontier.rs:15-17`) |
| Typed datasets; export formats | no datasets; Markdown, JSON, a directory, JSON lines, WARC (`pagesift-sink/src/out/`) | the crawl file is a documented SQLite schema; CSV, XLSX, reports (`os-export`) |
| Delivery to external stores; guarantees | webhooks with a durable outbox; incremental collection "at least once" (`architecture.md:97`) [docs] | not found |
| Hooks, plugins; isolation | in-process hooks and `[[rules]]`; no isolation (`hooked.rs`) | an end-of-crawl hook; no plugins |
| Distributed or partitioned crawl | **yes:** gateway, workers, standby; a ledger of tasks, leases and fences (`pagesift-cluster/src/ledger/mod.rs:1-8`) | no |
| Scheduling of recurring crawls | monitors (`pagesift-api/src/monitor/schedule.rs`) | through the OS scheduler (`os-sched`) [docs] |
| Usage or spend limits | per-API-key limits (`docs/pagesift.example.toml:21-25`); agent budgets [docs] | not found for crawling |
| Response cache; WARC or HAR; replay | result cache (`engine/cache.rs`); WARC out and in "with no network" (`README.md:137`) [docs]; HAR: not found | not found |
| SSRF or egress protection | **yes:** guarded resolver, private-network and DNS-rebinding guards, per redirect hop (`pagesift-net/src/{ssrf,dns}.rs`; `policy.rs:442, :453`) | not found for crawl targets; the MCP HTTP transport is loopback-only with a token (`os-mcp/src/http.rs:1`) |
| Layered settings; operator lock | file, flags, environment; administrator switches such as `allow_crawl_ignore_robots` (`policy.rs:27-29`) | settings and profiles; MCP tool classes off by default |
| Metrics, tracing, run report | Prometheus `/metrics`, an audit log, `--explain`, a stop reason per crawl (`pagesift-api/src/metrics.rs:1`; `runner/mod.rs:287-300`) | diagnostic counters, progress every 100 ms, heartbeat (`crawl.rs:51-54`) |
| SDK languages; CLI; MCP | Python, Node.js, Rust, a C ABI with eleven bindings; CLI; MCP (`README.md:41`) | none; CLI; MCP (read-only tools today) |
| Memory per in-flight page and per known URL | 8 bytes per seen URL; "18–377 MB peak per worker" [claim] (`README.md:44`) | 20 bytes per seen URL, about 200 bytes per queue entry in RAM (`queue.rs:46-47`) |

## F2. crawlee-rs and crawlberg

| Feature | crawlee-rs | crawlberg |
|---|---|---|
| Resume after a clean stop | yes with `CRAWLEE_PURGE_ON_START=false` (`README.md:100-101`) [docs] | no by default (`defaults/store.rs`) |
| Resume after a kill | partial (Q2) | no |
| Frontier and seen set | the backend: files or a `HashMap` and `BTreeMap`; plus 8 MiB of fingerprints | `Mutex<VecDeque>`, `Mutex<AHashSet<String>>`, unbounded |
| Exact duplicate check | yes in the backend; fingerprint cache in front | yes |
| URL normalization; learned; traps | `utm_*` removed, parameters sorted, host lowercased, trailing slash, fragment (`crawlee-utils/src/url.rs:11-24`); no; no | `normalize_url_for_dedup`; not found; not found |
| robots.txt by default; Crawl-delay | no (`crawler.rs:113`); honoured by the throttling manager | no (`types/config.rs:527`); a crawl delay in the throttle |
| Per-domain concurrency and delay | no cap; delay 0 | per-domain throttle; `max_concurrent` 10 |
| Politeness shared | no | not in the repository |
| Adaptive throttling, 429, Retry-After | 2 s doubling to 60 s, Retry-After, no retry spent (`throttling.rs:8-10, :19-21`) | backoff to 60 s (`defaults/rate_limiter.rs:27`) |
| Fair scheduling across domains | no | host turns and host-aware pops (`crawl_loop.rs:485`) |
| Retries; what a handler repeats | 3; the whole request, its journal rolled back (`crawler.rs:104, :1438-1440`) | a `RetryPolicy` trait |
| HTTP and browser; automatic choice | no | yes, `BrowserMode::Auto` (ADR 0002) |
| Headless browsers | none | Chrome through a chromiumoxide fork |
| TLS impersonation | `impit`, outside the workspace | not verified (`crawlberg-bypass`) |
| Stealth, challenges | blocked-page selectors only (`http.rs:71-75`) | WAF detection and bypass, `Stealth` mode |
| Proxy rotation, session pool | yes (`session.rs`, `proxy.rs`) | `ProxyProvider` trait; pools in the enterprise product [docs] |
| Ad blocking; consent | no | not found |
| Main content; Markdown | no | Markdown always on (ADR 0004) |
| Structured extraction; by a model | CSS through a `scraper` facade, typed JSON; no | metadata, JSON-LD; an LLM extractor (`defaults/llm_extractor.rs`) |
| Sitemaps; feeds; revisit | yes; no; no | yes (`sitemap.rs`); not found; not found |
| Scope, depth, limits | enqueue strategies, depth, requests per crawl and per minute | depth, `max_pages`, a `PageBudget` |
| Datasets; exports | `Dataset`; `.json`, `.jsonl` (`crawler.rs:895-911`) | result structs; WARC (`warc.rs`) |
| Delivery; guarantees | a request-scoped transaction applied after the handler | `CrawlStore`, `EventEmitter` traits, no-op defaults |
| Hooks; isolation | typed middleware and hooks, in process | seven traits and a Tower stack, in process |
| Distributed | several processes may share a file queue through locks (`file_system.rs:72-74`) | only by implementing `Frontier::claim` |
| Scheduling | no | enterprise [docs] |
| Usage limits | requests per crawl | `PageBudget` |
| Cache; WARC; replay | no | `CrawlCache` trait, a Tower cache layer, WARC |
| SSRF protection | not found | on by default (ADR 0005; `net/ssrf.rs`) |
| Layered settings; lock | code, `CRAWLEE_*`, `crawlee.json`, defaults (`configuration.rs:3`); no | one `CrawlConfig` |
| Metrics, tracing, report | `Statistics`, `tracing` spans | OpenTelemetry (`telemetry/`) |
| SDKs; CLI; MCP | Rust; none; none | 14 bindings; CLI; MCP and REST |
| Memory figures | benchmark RSS only | not found |

---

# G. Against Goodfetch, structure only

## G1. pagesift

| Aspect | pagesift | Goodfetch (reported) | Which the difference favours |
|---|---|---|---|
| Owner of the Frontier and the visited set | the crawl's future, local variables, no lock (`runner/mod.rs:61-69`) | the run file's tables through the run-state writer's actor; per-domain queues of 64 owned by the delivery loop (`CS` §3) | pagesift for speed; Goodfetch for safety: a decision and its row commit together |
| Tasks per page | none: a future in the crawl's `FuturesUnordered` | one task per attempt in the loop's `JoinSet`, plus hops to three other owners (`T-http` §4) | pagesift has fewer hand-offs; Goodfetch's attempts can run on any worker thread while one pagesift crawl's futures share one |
| CPU work | one job on a resident per-core pool with warm thread-local buffers (`cpu.rs`) | a hand-off to Tokio's blocking pool under one permit per core (`T-http` step 18; `ES` §8.2) | pagesift for speed and memory; both keep parsing off runtime threads |
| Admission held during analysis | yes, on purpose (`fetch.rs:78`) | yes: the HTTP admission is given back after the analysis (`T-http` §10a) | the same choice; it bounds memory in both |
| Durable writes per page | none, or two log appends for a server job, fsync at most once a second | two writer jobs and three to four Politeness transactions; an fsync per outcome group at `full` (`T-http` §6) | pagesift for speed; Goodfetch for safety and exact resume |
| Politeness | an in-memory table per host: a mutex and a per-host async gate | a Permit per request from the Politeness actor's SQLite store, shared by a user's Runs and engines (`ES` §8.4) | pagesift for speed; Goodfetch for capability |
| Duplicate check | 64-bit hash in memory | exact, in the run file (`CS` §5) | Goodfetch for safety; pagesift for memory |
| Learned URL rules | yes, in memory, per crawl, from identical-text page pairs; lost at the crawl's end | learned identities and rules in the run file (`CS` §5; `UN` §3) | both have the capability, which `UN` §3 lists among those "no competitor has"; Goodfetch's survives a resume |
| HTTP client | its own on hyper, 16 KiB buffers | reqwest behind `Transport::send` (`T-http` step 16) | pagesift for memory at many hosts; Goodfetch for the seam |
| Allocator | a shipped small-object allocator and fixed glibc thresholds | none reported | pagesift for memory and speed |
| Leases and fencing | in the cluster's ledger, between gateway and workers (`ledger/mod.rs:1-8`) [docs] | a Lease and a run epoch per attempt in one engine (`CS` §8.4) | different places for the same idea; Goodfetch's fences each output |

## G2. OpenSpider

| Aspect | OpenSpider | Goodfetch (reported) | Which the difference favours |
|---|---|---|---|
| Where a decision is made | in memory under one mutex; the record follows in a batch | inside the writer's job, with its row (`CS` §6) | OpenSpider for speed; Goodfetch for safety (no page is fetched twice after a kill) |
| What a kill costs | it resumes from the file; up to about 5,000 pages fetched again, stated as a constant | an attempt's Lease is settled on resume (`CS` §8.4); `UN` §3 lists resume after `SIGKILL` among what "no competitor has" | Goodfetch for safety; OpenSpider states its bound in code |
| Group commit | by thresholds: 200 pages or 100 ms, growing to 4,000 pages, 8 MiB or 500 ms under backlog | "what queued while the previous commit ran", no timer or size target (`ES` §8.1) | OpenSpider for throughput under load; Goodfetch for latency of each answer |
| Sync | none during the crawl (`NORMAL`), `FULL` at the end | an fsync per outcome group at the default `full` (`T-http` §6) | OpenSpider for speed; Goodfetch for safety against a power cut |
| Statements on the writer | row inserts only; decisions, URL parsing and keying happened in the worker | parsing, keying, PSL lookups and 9 to 10 statements per new link on the writer's thread (`CS` §5, §7) | OpenSpider for speed |
| Queue in memory | a window of 10,000, the rest in the file | 64 per domain, the rest in the run file (`CS` §8.5) | similar shape; Goodfetch's is per domain and fair |
| Backpressure | bytes, taken before the fetch | governor admissions and bounded mailboxes (`CD` Q1) | OpenSpider bounds memory directly; Goodfetch bounds work in flight |
| WAL checkpoints | thresholds of 256 to 512 MiB that grow with the file | `PASSIVE` past 16 MiB (`ES` §8.1) | OpenSpider for write throughput; Goodfetch for a small WAL and quick recovery |
| Fairness and Politeness | one site, BFS order | fair turns over per-domain queues (`UN` §4) | Goodfetch for capability |

## G3. crawlee-rs and crawlberg

| Aspect | Competitor | Goodfetch (reported) | Which the difference favours |
|---|---|---|---|
| Who takes the next request | crawlee-rs: the page's task (`crawler.rs:1314-1322`) | the loop leases a batch, serially (`CD` Q1) | crawlee-rs for speed; Goodfetch for one owner of admission |
| The handler | crawlee-rs: a Rust closure in the page's task | a handler in the Client's process, over the Connection, under a Lease (`CD` Q3) | crawlee-rs for speed; Goodfetch for capability (handlers in three languages) |
| A handler's outputs | crawlee-rs: Records journaled and applied after the handler; enqueues at once | Records, enqueues, seeds and Key-value writes staged and committed in the attempt's one outcome (`UN` §4) | Goodfetch for safety |
| Infrastructure seams | crawlberg: seven traits with in-memory defaults, `dyn` calls per page | concrete run file; `Gate`, `PermitRule` and `Transport` as the seams (`ES` §6) | crawlberg for replaceability; Goodfetch for a durable default |
| Extraction | crawlberg: `spawn_blocking` per page, no permit | the blocking pool under one permit per core (`ES` §8.2) | Goodfetch bounds concurrent analyses |

---

# Not verified

- **Nothing was run.** No throughput, memory or instruction figure is mine. Every benchmark figure above is the repository's.
- **crawlee-rs:** the file-system queue's write path, locking and syncing are in `apify/crawlee-storage`, a git dependency that is not in the clone. `session.rs`, `statistics.rs`, `sitemap_loader.rs`, `request_list.rs`, `robots.rs` and the autoscaling signals were read by outline only.
- **pagesift:** 270,000 lines; I read the crawl loop, the frontier, the CPU pool, the admission facade and the harness in full, and the single-page path, the limiter, the policy, the store, the allocator, the HTTP client and the cluster by their headers and the functions on the page's path. Not read: `crawl_focused`, the browser path (`pagesift-cdp`, `render.rs`), `pagesift-plan`, `pagesift-content`, `pagesift-stat`, the cluster's ledger beyond its header, the store's transaction code. Statements marked [docs] for the cluster, the browsers and challenge handling rest on its documents. Whether the API server changes the store's default sync policy: not checked. The raw line behind Spider's 5.5 GB: not found. Why Spider uses 4 to 5.5 GB in that harness: not investigated; the harness runs 200 `Website` values at once with a Markdown subscriber each.
- **OpenSpider:** `os-store/src/writer.rs` (the statements of a batch), `os-fetch`, `os-url`, `os-parse`, `os-render`, `host_pace.rs` past its first lines and `queue_disk.rs` were not read; the checklist rows citing `ARCHITECTURE.md` or the specification are [docs]. Behaviour after a power cut is my reading of SQLite's `NORMAL` mode, not the repository's statement.
- **crawlberg:** read in part: the loop's refill, selection and exit paths, the default frontier, three ADRs. Not read: `http.rs`, the Tower layers, the browser pool, the rate limiter's body, `host_turn.rs` past its types, link discovery. TLS impersonation in `crawlberg-bypass`: not verified. Its section B3 steps 2 and 4 are from function names and headers.
- **Scrapy and Crawlee** were not read here; Q3 compares with Spider as `competitors/spider.md` reports it.
- **Goodfetch's side** is the review's reports as written; I opened no Goodfetch source.
