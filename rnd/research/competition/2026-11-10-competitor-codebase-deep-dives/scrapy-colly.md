# Competitors: Scrapy and Colly

Read on 2026-11-10 from the clones under `/mnt/HC_Volume_107255002/review-clones/`. Nothing was built or run; every count is read from code. Marks: **[code]** I read the code that does it, **[docs]** the project's own documentation says so, **[claim]** a figure its repository asserts and I cannot check.

**Citations.** In part A every `path:line` stands for `scrapy@2.20.0:path:line`; in part B for `colly@v2.2.0:path:line`. In part A a path that does not start with `docs/`, `extras/` or `pyproject.toml` is under the package folder `scrapy/`; a bare `name.rst` is `docs/topics/name.rst`; `default_settings.py` is `scrapy/settings/default_settings.py`, `handlers/…` is `scrapy/core/downloader/handlers/…` and `settings.py.tmpl` is `scrapy/templates/project/module/settings.py.tmpl`. Goodfetch's side is cited from the review's own files as "reported": `traces/http-tier-page.md` (T), `code/crawl-delivery.md` (D), `code/crawl-state.md` (S), `understanding.md` (U).

**LSP.** `documentSymbol` answered on the Scrapy clone (`scrapy/core/engine.py`, full symbol tree). It did not answer on Colly ("No LSP server available for file type: .go"). The rest was `rg` and Read.

---

# A. Scrapy

## A1. Identity

| | |
|---|---|
| Repository, tag, commit | `scrapy/scrapy`, tag `2.20.0`, `4a421e451845ac0b3047402e43dc285a37ca7664`, committed 2026-11-06T19:20:35+01:00 |
| Version in its manifest | `2.20.0` (`VERSION`; `pyproject.toml` declares the version dynamic) |
| Licence, language | BSD-3-Clause; Python ≥ 3.11 (`pyproject.toml`) |
| Size | 38,503 lines of `.py` under `scrapy/`. Largest files: `crawler.py` 1,366, `core/downloader/handlers/http11.py` 1,173, `extensions/feedexport.py` 1,142, `core/engine.py` 1,081 |
| What it says it is | "A high-level Web Crawling and Web Scraping framework" (`pyproject.toml`) |

## A2. How it is built

**Process model.** One process, one event-loop thread. [docs] "everything except DNS resolution and code you explicitly move to a thread runs in a single thread. One CPU core is the ceiling" (`docs/topics/optimize.rst:83-86`). [code] The threads are: DNS on Twisted's pool of 10 (`settings/default_settings.py:562`; `resolver.py:31`), response decompression (`downloadermiddlewares/httpcompression.py:179`), the `file://` read, feed and media storage uploads (`extensions/feedexport.py:210`; `pipelines/files.py:291`). No worker process, no server, no queue service. Several crawlers can share the process and its loop (`crawler.py:992-1073`); each has its own engine and limits.

**Runtime.** Twisted's reactor on top of asyncio by default (`default_settings.py:666-667`), or asyncio alone when `TWISTED_REACTOR_ENABLED` is false, with aiohttp as the HTTP handler (`crawler.py:294-309`). 2.20.0 is mid-migration: each core method exists as a coroutine and as a deprecated `Deferred` twin (`core/engine.py:319-327, :372-380, :662-669`).

**Main types and what each owns** [code]:

| Type | Owns |
|---|---|
| `Crawler` (`crawler.py:118`) | one crawl: a copy of the settings, signals, stats, extensions, the engine |
| `ExecutionEngine` (`core/engine.py:179`) | an eight-state lifecycle (`:84-139`); one `_Slot` holding the `inprogress` set, the scheduler and `nextcall`, a "call once on the next loop turn" (`:142-176`; `utils/reactor.py:62-96`); the `Downloader`; the `Scraper` |
| `Scheduler` (`core/scheduler.py:140`) | the duplicate filter, a memory priority queue, and a disk one when `JOBDIR` is set |
| `DownloaderAwarePriorityQueue` (`pqueues.py:329`) | one `ScrapyPriorityQueue` per download slot, each with one queue per priority value |
| `Downloader` (`core/downloader/__init__.py:226`) | the `active` set, `slots: dict[str, Slot]`, the download handlers, the downloader middleware chain and the bytes-in-memory account |
| `Slot` (`:85-175`) | one domain: `concurrency`, `delay`, `jitter`, its `queue`, `transferring`, `lastseen` |
| `Scraper` (`core/scraper.py:143`) | a queue of responses, the spider middleware chain, the item pipelines |

**What bounds work in flight** [code]. The engine pops requests `while not self.needs_backout()` (`core/engine.py:504-506`). Backout is true when (a) `len(downloader.active)` reaches `CONCURRENT_REQUESTS` (16), or (b) the bytes of responses still alive, plus a rough size per request in flight, reach `RESPONSE_MAX_ACTIVE_SIZE` (5 MB) (`core/downloader/__init__.py:336-357`). The bytes are counted when a response arrives and discounted by a `weakref.finalize` on the `Response` object (`core/downloader/middleware.py:142-166`): backpressure follows Python's garbage collection of the response, so it covers the callback, the pipelines and anything else holding it. If nothing moves for 5 s the downloader runs `gc.collect()` and then lets one request through (`:359-411`). Each `Slot` bounds its domain by `free_transfer_slots()` and a timer for the delay (`:511-552`). Items from one response run through the pipelines at most `CONCURRENT_ITEMS` (100) at a time, by a semaphore (`core/scraper.py:508-511`; `utils/asyncio.py:142-155`).

**Not bounded.** The scheduler's queues and the seen set (A4).

**Channels and locks.** None on the request's path: every structure is a plain `dict`, `set` or `deque` touched from the one thread. Hand-offs are `Deferred`s and `call_later(0)`.

**Where state lives, and what a crash loses.**

- Default: all in memory. A crash loses the crawl.
- With `JOBDIR` [code]: `requests.queue/<slot>-<md5>/<priority>[s]/` holds one queuelib file queue per slot and priority, each request pickled (`pqueues.py:428-437`; `squeues.py:85-87, :136-142`); `requests.queue/active.json` lists the live priorities, written at close, or every `JOBDIR_SYNC_EVERY` changes through a temporary file and a rename (`core/scheduler.py:377-386, :492-503, :555-559`); `requests.seen` gets each new fingerprint appended, with no flush (`dupefilters.py:144-146`); `spider.state` is a pickle written when the spider closes (`extensions/spiderstate.py:42-45, :55-61`).
- [docs] "Job pausing and resuming is only supported when the spider is paused by stopping it cleanly. Forced, sudden or otherwise unclean shutdown can lead to data corruption in the job directory" (`docs/topics/jobs.rst:104-107`). The default disk queue format "is only guaranteed to be complete after a clean shutdown"; SQLite queue classes write "each request … within its own transaction" at a stated speed cost (`docs/topics/security.rst:319-338`).
- [code] A request is removed from its queue when it is popped (`core/scheduler.py:485-490`) and its fingerprint is recorded when it is enqueued (`:398-405`). A request in flight at a kill is therefore in neither the queue nor the "not seen" set on resume: it is not crawled. The same holds for requests dropped by the second Ctrl-C's "fast" stop (`core/engine.py:572-581`; `core/downloader/__init__.py:747-785`). There is no lease and no acknowledgement.
- A request that does not pickle stays in the memory queue and is lost at a pause [docs] (`jobs.rst:144-145`).

**How it extends** (question 2). Everything is a class named by a dotted path in a setting, built through `from_crawler(crawler)`; raising `NotConfigured` switches it off (`middleware.py:85-111`).

| Mechanism | What a user changes without touching the core | Its docs |
|---|---|---|
| Downloader middlewares (`process_request`, `process_response`, `process_exception`) | "the HTTP layer itself": proxies, auth headers, retrying, redirecting, answering without the network. 16 built in, ordered by an integer (`default_settings.py:354-373`). A method may return a `Response` (short-circuit) or a new `Request` (reschedule) (`core/downloader/middleware.py:210-272`) | `docs/topics/concepts.rst:43-52` |
| Spider middlewares (`process_start`, `process_spider_input`, `process_spider_output`, `process_spider_exception`) | filter or add items and requests around callbacks; 7 built in (`default_settings.py:635-645`) | `concepts.rst:54-62` |
| Item pipelines | clean, validate, drop, store items (`pipelines/__init__.py:31-46`) | `concepts.rst:64-70` |
| Extensions and 25 signals (`signals.py:8-32`) | "the wildcard": stats, memory limit, AutoThrottle, feed export, close conditions are all extensions (`default_settings.py:388-401`) | `concepts.rst:80-95` |
| Whole components by setting | `SCHEDULER`, `DOWNLOADER`, `DUPEFILTER_CLASS`, `SCHEDULER_PRIORITY_QUEUE`, the four queue classes, `ITEM_PROCESSOR`, `STATS_CLASS`, `REQUEST_FINGERPRINTER_CLASS`, `ROBOTSTXT_PARSER`, download handlers per scheme or by name (`default_settings.py:324-332, :346, :378, :486, :580, :603-612, :649`) | `docs/topics/components.rst` |
| `Request.meta` keys | per-request switches: `download_slot`, `proxy`, `cookiejar`, `download_handler`, `dont_retry`, `delay`, `body_file` | `docs/topics/request-response.rst` |
| Settings priorities | six levels: default 0, command 10, add-on 15, project 20, spider 30, command line 40 (`settings/__init__.py:31-38`); add-ons are classes that edit settings (`addons.py:29-40`) | `docs/topics/settings.rst:33-44` |

All of it runs in the engine's process on the event-loop thread. Nothing isolates a component: any of them holds `crawler.engine` and may read or write the others.

## A3. One crawled page, end to end

1. A callback yields a `Request`; `Scraper._process_spidermw_output_async` calls `engine.crawl` (`core/scraper.py:540-542`; `core/engine.py:620-627`).
2. `_schedule_request` sends `request_scheduled` (the off-site filter drops here, `downloadermiddlewares/offsite.py:76-98`), then `scheduler.enqueue_request` (`core/engine.py:629-660`).
3. `enqueue_request` (`core/scheduler.py:388-414`): `df.request_seen` computes a SHA-1 over method, canonical URL and body (`utils/request.py:105-119`), tests and adds it in a `set` (`dupefilters.py:140-147`). **Durable, `JOBDIR` only:** the fingerprint's append; the pickled request's push onto its slot's disk queue. Both happen synchronously on the event-loop thread.
4. `nextcall.schedule()` (`core/engine.py:627`): **hand-off** to the next loop turn, same thread.
5. `_start_scheduled_requests` pops while not backing out (`:499-538`). `DownloaderAwarePriorityQueue.pop` builds `(active downloads, slot)` for every slot with pending requests and takes the minimum, round-robin on ties (`pqueues.py:316-317, :412-426, :444-463`). **Durable, `JOBDIR` only:** the disk pop.
6. `_download` → `Downloader.fetch`: `active.add`, rough size counted, then the middleware chain (`core/engine.py:699-717`; `core/downloader/__init__.py:289-320`).
7. `process_request` of each middleware in order (`core/downloader/middleware.py:210-233`). `RobotsTxtMiddleware` awaits the host's parser; the first request for a host downloads `/robots.txt` through `engine.download_async` and others wait on its `Deferred` (`downloadermiddlewares/robotstxt.py:180-218`).
8. `_enqueue_request` (`core/downloader/__init__.py:480-509`): the slot keyed by hostname (`:445-456`), `(request, Deferred)` appended to `slot.queue`, `_process_queue`.
9. `_process_queue` (`:511-552`): when the slot's delay has not elapsed, a `call_later`; otherwise one task per free transfer slot.
10. `handlers.download_request_async` picks the handler by scheme or by `meta["download_handler"]` (`core/downloader/handlers/__init__.py:182-210`). The default is Twisted's HTTP/1.1 agent over a bounded keep-alive pool, `maxPersistentPerHost` equal to the per-domain concurrency (`handlers/http11.py:223-291`). **Hand-off to a thread:** DNS.
11. The response returns: its size is counted and a finalizer armed; `response_downloaded` fires, where AutoThrottle moves `slot.delay` (`extensions/throttle.py:59-125`); `_end_transfer` restarts the slot's queue (`core/downloader/__init__.py:576-601, :721-734`).
12. `process_response` in reverse order (`core/downloader/middleware.py:235-272`): cache store, stats, cookies, redirect, decompression (**hand-off to a thread**), retry. A middleware that returns a `Request` sends it back to step 1 (`core/engine.py:584-586`).
13. `_handle_downloader_output` → `scraper.enqueue_scrape` → `_scrape_next` schedules `_scrape` (`core/engine.py:568-594`; `core/scraper.py:256-281`).
14. `process_spider_input`, then the request's callback, then its output through `process_spider_output` (`core/spidermw.py:76-99, :166-194`; `core/scraper.py:365-424`). Parsing happens here, in user code, on the loop thread.
15. Each output (`core/scraper.py:532-544`): a `Request` goes to step 1; an item goes through the pipelines, then `item_scraped`, on which the feed exporter serializes it to a local file (`:578-640`). Feed files for remote storages are uploaded at the end of the crawl or per batch [docs] (`docs/topics/feed-exports.rst:324-339`).
16. The request leaves `inprogress` and `nextcall.schedule()` runs (`core/engine.py:549-558`).

Per page with defaults: no durable write, no lock, no cross-thread hop but DNS and decompression.

## A4. What makes it fast or capable; weak points

**Structural choices** [code]:

- **One thread owns everything.** Dedup is a set lookup, the per-domain limit is arithmetic on a `Slot`, the frontier push is an append. No message passes between owners.
- **Admission is a pull loop woken by events**, not a poll: every completion calls `nextcall.schedule()`, coalesced to one run per loop turn (`utils/reactor.py:74-79`); a 5 s heartbeat covers schedulers that report pending work but return none (`core/engine.py:189, :478`).
- **Backpressure on bytes**, not on counts: slow callbacks stop the scheduler from being drained once 5 MB of bodies are alive.
- **Domain-aware fairness is the default queue**, so a broad crawl does not fill its global concurrency with one host.
- **Two ordered chains with "return a new Request" as the universal exit** make redirects, retries, robots.txt, cookies, caching and proxies ordinary components. The core has no retry or redirect code.
- **Durability is opt-in** and stays off the default path.
- **Inline requests:** a callback can `await` a `Request` (`http/request/__init__.py:452-475`), limited separately so it cannot deadlock the byte cap (`core/downloader/__init__.py:606-646`).

**Weak points its own code and docs show:**

- One core for parsing, pipelines and I/O dispatch together [docs] (`optimize.rst:83-86`); a slow callback delays every download in flight (`optimize.rst:212-221`). An extension exists only to warn about it (`extensions/event_loop_lag.py`). More cores means more processes, each with its own limits and frontier (`docs/topics/practices.rst:426-436`).
- With `JOBDIR`, the pickle, file or SQLite writes of the scheduler and the duplicate filter run on that same thread (`dupefilters.py:230`; `core/scheduler.py:446-470`).
- Frontier and seen set are unbounded in memory: [docs] "`len(engine.scheduler.mqs)` grows without settling … This is what makes long crawls run out of memory" (`optimize.rst:74-76`). `requests.seen` is loaded whole into a set at start (`dupefilters.py:117-120`).
- Components reach into each other's private state: AutoThrottle writes `downloader._delay` and slot delays (`extensions/throttle.py:46, :98, :125`); the priority queue reads `crawler.engine.downloader.slots` (`pqueues.py:312-326`); the downloader reads `engine._slot.scheduler` and `engine.scraper.slot` (`core/downloader/__init__.py:372-379`). `Crawler.engine` is documented as "not yet stable" (`crawler.py:123-125`).
- The byte cap depends on garbage collection; a reference kept in `meta` stalls the crawl until the 5 s bypass (`docs/topics/settings.rst:2071-2076, :2081-2088`).
- Retries carry no wait: the copy is rescheduled at priority −1 (`downloadermiddlewares/retry.py:106-111`); 429 is in the retry list (`default_settings.py:598`); nothing reads `Retry-After` (not found by `rg`). `Crawl-delay` is parsed and not applied [docs] (`optimize.rst:152-155`; `robotstxt.py:67`).
- Features that do not compose: `DownloaderAwarePriorityQueue` refuses `CONCURRENT_REQUESTS_PER_IP` (`pqueues.py:382-385`); a job resumes only with the same queue class and the same Scrapy version (`pqueues.py:387-396`; `jobs.rst:112-115`); the HTTP/2 handler has no proxy support (`docs/topics/download-handlers.rst:195-198`).
- Defaults a security reviewer would note: certificates are not verified (`default_settings.py:344`); `file://` URLs are fetched (`security.rst:197-206`); a local HTTP server that runs arbitrary code is on (`default_settings.py:573`; `security.rst:228-236`); job state is pickle, so the job directory must be trusted (`jobs.rst:34-36`).

## A5. Its own performance claims

- [claim] "Scrapy is able to crawl about 3000 pages per minute in the hardware where you run it" (`docs/topics/benchmarking.rst:78`). The figure comes from a sample log dated 2016-12-16 of Scrapy 1.2.2 on unnamed hardware. `scrapy bench` starts a local HTTP server in a subprocess and runs a spider that follows every link for 10 s (`commands/bench.py:22-34, :61-78`); the docs present it as a baseline for the reader's machine, not a published result.
- `extras/qps-bench-server.py` and `extras/qpsclient.py` exist; not read.
- No other figure found.

---

# B. Colly

## B1. Identity

| | |
|---|---|
| Repository, tag, commit | `gocolly/colly`, tag `v2.2.0`, `fe55a16e8d16a006df76b5edc57cfaf83ae0b3ea`, committed 2025-03-27T11:42:01+01:00 |
| Version in its manifest | `go.mod` carries none (module `github.com/gocolly/colly/v2`, Go 1.23); the `VERSION` file reads `2.1.0` at this tag and `CHANGELOG.md` stops at 2.1.0 |
| Licence, language | Apache-2.0; Go |
| Size | 4,167 lines of `.go` outside tests and examples; `colly.go` is 1,583 of them and `extensions/random_user_agent.go` 539 |
| What it says it is | "Lightning Fast and Elegant Scraping Framework for Gophers" (`README.md:3`) |

## B2. How it is built (question 3: how little there is)

**A library, one central type.** `Collector` (`colly.go:55-137`) holds 19 exported option fields, seven lists of callbacks, the robots.txt map, the `storage.Storage`, the `httpBackend`, a `WaitGroup` and one `RWMutex`.

**Concurrency** [code]. Synchronous by default: `Visit` → `scrape` → `fetch` on the caller's goroutine (`colly.go:514-521, :663`), so a callback that calls `e.Request.Visit` recurses (`request.go:118-120`): the crawl is a depth-first recursion on one stack. With `Async`, each `scrape` starts `go c.fetch(...)` (`:659-661`) and `Wait()` waits on the `WaitGroup` (`:901-903`). Nothing bounds the goroutines started. The Go runtime spreads them over the cores.

**The limit rule** (`http_backend.go:44-64`). A `LimitRule` has a domain glob or regexp, `Parallelism`, `Delay` and `RandomDelay`, and one buffered channel of `Parallelism` places (`:67-72`). `Do` finds the first rule matching the host (`:117-129`), takes a place, sends, and in a `defer` sleeps `Delay + random` before giving the place back (`:170-181`). Two consequences read from the code: the channel belongs to the rule, so a rule over `*` caps all matching domains together, where the README says "maximum concurrency per domain" [docs] (`README.md:40`); and the `defer` runs before `Do` returns, so each response waits the delay before its callbacks see it. No rule exists by default.

**HTTP.** Go's `net/http` client with a cookie jar and a 10 s total timeout (`http_backend.go:96-103`). The body is read whole, up to `MaxBodySize` (10 MB) (`:199-214`; `colly.go:476`). `SetProxyFunc` turns keep-alive off (`colly.go:1086-1096`).

**Storage and queue interfaces.** `storage.Storage`: `Init`, `Visited(uint64)`, `IsVisited(uint64)`, `Cookies`, `SetCookies` (`storage/storage.go:30-42`). The one implementation here is a `map[uint64]bool` behind an `RWMutex` (`:47-83`). `queue.Storage`: `Init`, `AddRequest([]byte)`, `GetRequest()`, `QueueSize()` (`queue/queue.go:18-28`); the one implementation is a linked list capped at `MaxSize` (100,000 when created by `queue.New`), past which a request is refused with `ErrQueueFull` (`:43-51, :62, :231-247`). `Queue.Run` starts `Threads` goroutines that call `req.Do()` and one loop that pops and hands requests over an unbuffered channel (`:133-212`). Requests serialize as JSON (`request.go:167-196`).

**State and crashes.** Everything is in memory; a crash loses the crawl. The only file written is the optional response cache (B3). Other stores can sit behind the two interfaces; none is in this repository.

**Extension.** Seven callback kinds: `OnRequest`, `OnResponseHeaders`, `OnResponse`, `OnHTML` (CSS selector), `OnXML` (XPath), `OnError`, `OnScraped` (`colly.go:905-1025`). An "extension" is a function that registers callbacks: `Referer`, `URLLengthFilter`, `RandomUserAgent` (`extensions/referer.go:10-19`; `extensions/url_length_filter.go:8-14`; `extensions/random_user_agent.go:27-38`). Also replaceable: the `http.Client`, its transport, the proxy function, the redirect handler, a `debug.Debugger`. Settings are option functions, then `COLLY_*` environment variables (`colly.go:240-309`).

## B3. One crawled page, end to end

1. `Request.Visit(href)` → `Collector.scrape(url, "GET", depth+1, …)` (`request.go:118-120`).
2. `scrape` (`colly.go:612-664`): WHATWG parse, then `url.Parse` of its output (`:613-620`); headers; `http.NewRequest` (`:641`).
3. `requestCheck` (`:745-789`): `MaxDepth`; `MaxRequests`; URL filters and domain lists (`:791-823`); robots.txt if enabled (`:825-884`); then the visited test: FNV-1a 64 of normalized URL and body (`:1574-1583`), `store.IsVisited`, then `store.Visited` (`:778-786`), two separate lock acquisitions (`storage/storage.go:70-83`).
4. `wg.Add(1)`; **hand-off:** `go c.fetch(...)` when `Async`, else an inline call (`:658-663`).
5. `fetch` (`:666-743`): `OnRequest` callbacks (`:687`), then `backend.Cache` (`:711`).
6. `Cache` (`http_backend.go:131-167`): with `CacheDir` and a GET, a gob file named by the URL's SHA-1 is read if present and returned when its status is below 500. After a fetch the response is encoded to `<hash>~` and renamed: the **only durable write**. No expiry.
7. `Do` (`:169-220`): the rule's place (blocks here), `Client.Do`, `OnResponseHeaders` through `checkHeadersFunc` (`:193`), body read and gunzip, the deferred sleep, the place given back.
8. Back in `fetch`: `OnError` for an error or a status of 203 and above (`colly.go:715, :1259-1288`); charset fix (`:723`); `OnResponse` (`:728`).
9. `handleOnHTML` (`:1143-1196`): one goquery parse of the body (`:1165`), then per registered selector `doc.Find` and the callback per node, inline. Links are followed by the callback calling step 1.
10. `handleOnXML` (`:1198-1257`): when any XPath callback is registered and the content is HTML, a second parse with another library (`:1209`).
11. `OnScraped` (`:740`); `wg.Done()`.

No task hand-off but the goroutine start; no lock held across the fetch; no durable write without `CacheDir`.

## B4. What makes it fast or capable; weak points

**Structural choices** [code]:

- **Almost nothing sits between a URL and the socket:** one hash, one map lookup, a goroutine, the standard HTTP client. No frontier object, no scheduler, no state file.
- **A goroutine per request** uses every core for fetch, parse and callbacks without any design of its own.
- **Callbacks keyed by selector** let one parse serve all extraction of a page.
- **Small seams where a user needs them:** storage, queue storage, transport, proxy function.

**Weak points its code shows:**

- The central type holds every concern (options, callbacks, robots cache, counters); a `Clone` shares the backend, the store, the robots map and the lock (`colly.go:1345-1380`).
- The visited test and set are not one step, so two goroutines can both pass for the same URL (`:778-786`). The key is a 64-bit hash: two different requests with the same hash count as one.
- robots.txt is fetched outside the lock, so concurrent first requests to a host each fetch it (`:826-868`).
- `MaxRequests` is compared with a counter read without the atomic load its writers use (`:750, :680`).
- No retry, no backoff, no reading of `Retry-After` or `Crawl-delay`; `Request.Retry()` is manual (`request.go:153-159`).
- No `recover()` anywhere (`rg`): a panicking callback ends the process.
- Sync mode recurses per link followed; Async mode has no global bound.
- A document is parsed twice when both callback kinds are registered.

## B5. Its own performance claims

- [claim] "Fast (>1k request/sec on a single core)" (`README.md:39`). No machine, site, settings, date or benchmark code in the repository.

---

# C. Feature checklist (Foxhound's rows)

| Feature | Scrapy (part A citations) | Colly (part B citations) |
|---|---|---|
| Resume after a clean stop | **yes**, with `JOBDIR` (`docs/topics/jobs.rst:43-50`; `core/scheduler.py:377-386`) | **no**: only in-memory stores (`storage/storage.go:44-51`; `queue/queue.go:41-51`) |
| Resume after a process kill, every page still crawled once | **partial**: unsupported with defaults (`jobs.rst:104-107`); SQLite queues with `JOBDIR_SYNC_EVERY=1` keep queued requests (`docs/topics/settings.rst:1726-1737`); a request in flight at the kill is lost and stays marked seen (`core/scheduler.py:398-405, :485-490`) | **no** |
| Where the frontier and the seen set live; what bounds their memory | memory priority queues; disk per slot and priority with `JOBDIR` (`pqueues.py:428-437`). Seen: a `set` of 20-byte digests (`dupefilters.py:103`), or SQLite with `DiskDupeFilter` (`:179-238`). No bound; `MEMUSAGE_LIMIT_MB` can close the crawl (`extensions/memusage.py:74, :140`; off by default) | `map[uint64]bool` (`storage/storage.go:48`); pending work is goroutines, or a list capped at 100,000 that refuses beyond (`queue/queue.go:62, :235-237`) |
| Exact duplicate check (no probabilistic filter) | **yes**: exact set of SHA-1 digests of method, canonical URL, body (`utils/request.py:108-119`; `dupefilters.py:140-147`) | **partial**: no Bloom filter, but a 64-bit FNV hash is the key and test-then-set is not atomic (`colly.go:778-786, :1574-1583`) |
| URL normalization; learned or configurable equivalence rules; trap detection | `w3lib.url.canonicalize_url` (`utils/request.py:107`); configurable by `REQUEST_FINGERPRINTER_CLASS` (`default_settings.py:580`); learned: **no**; traps: **no**, only `DEPTH_LIMIT` and `URLLENGTH_LIMIT` 2083 (`:307, :671`) | WHATWG normalization (`colly.go:295, :1566-1572`); URL-length extension; learned: **no**; traps: **no** |
| robots.txt obeyed by default; Crawl-delay | **partial**: off in the defaults, on in the generated project (`default_settings.py:602`; `templates/project/module/settings.py.tmpl:22`); Crawl-delay **not applied** (`docs/topics/optimize.rst:152-155`) | **no** by default (`colly.go:484`), opt-in; Crawl-delay not read (`:871-883`) |
| Per-domain concurrency and delay; default values | **yes**: 8 and 0 s, jitter ±50 %, 16 global (`default_settings.py:288-289, :318-319`); generated project 1 and 1 s (`settings.py.tmpl:26-27`); per-slot overrides (`:337`) | **partial**: none by default; `LimitRule`, whose cap is per rule (`http_backend.go:50-72, :170-181`) |
| Politeness shared across processes or machines | **no**: limits are per crawler [docs] (`docs/topics/practices.rst:426-436`) | **no**; shared by cloned collectors in one process (`colly.go:1366`) |
| Adaptive throttling or backoff on 429 and Retry-After | **partial**: AutoThrottle follows latency, off by default (`extensions/throttle.py:100-125`; `default_settings.py:255`); 429 retried at once; Retry-After **not found** | **no** |
| Fair scheduling across domains | **yes**: least-active slot first, round-robin on ties (`pqueues.py:412-426`; default at `default_settings.py:610`) | **no**: FIFO (`queue/queue.go:250-260`) |
| Retries; what a failed handler repeats | 2 retries on listed statuses and exceptions, as a rescheduled copy (`downloadermiddlewares/retry.py:95-111`; `default_settings.py:582-600`). A callback's exception is logged and counted; nothing is repeated (`core/scraper.py:440-472`) | manual `Request.Retry()` (`request.go:153-159`) |
| HTTP fetching and browser fetching in one crawl; automatic choice | **partial**: a handler per request by name (`core/downloader/handlers/__init__.py:182-207`); no browser handler in the repository; no automatic choice | **no** |
| Headless browser crawling: which browsers, through what | **not in the repository**; docs show playwright-python in a callback and name a plugin (`docs/topics/dynamic-content.rst:251-275`) | **no** |
| TLS and HTTP fingerprint impersonation | **no**; TLS version and cipher settings only (`default_settings.py:341-342, :349`) | **no**; a user may set a transport (`colly.go:1033-1035`) |
| Stealth, fingerprint control, CAPTCHA or challenge handling | **no**; docs point to a paid service (`docs/topics/practices.rst:552-555`) | random User-Agent extension only (`extensions/random_user_agent.go:27-38`) |
| Proxy rotation, session pool, sticky sessions | **partial**: `proxy` per request and from the environment (`downloadermiddlewares/httpproxy.py:56-75`); named cookie jars (`downloadermiddlewares/cookies.py:93-94`); no rotation, no pool | round-robin switcher (`proxy/proxy.go:31-58`); one cookie jar; no pool |
| Ad and tracker blocking; consent prompts | **not found** | **not found** |
| Main-content extraction; Markdown output | **not in the code**; docs show Trafilatura (`docs/topics/extraction.rst:19-23`) | **no** |
| Structured extraction by CSS or XPath; by a model (LLM) | **yes** for CSS and XPath (`selector/unified.py`; `parsel` in `pyproject.toml`); LLM: **no** | CSS (`colly.go:946`), XPath (`:961`), struct tags (`unmarshal.go:26-51`); LLM: **no** |
| Sitemaps; feeds; revisit or continuous crawling | `SitemapSpider` (`spiders/sitemap.py:33-39`); `XMLFeedSpider`, `CSVFeedSpider` (`spiders/feed.py:24, :179`); revisit: **no**, only the `spider_idle` hook (`core/engine.py:834-853`) | an XPath example on a sitemap (`_examples/shopify_sitemap`); `AllowURLRevisit` flag (`colly.go:83`); continuous: **no** |
| Scope, depth, budgets, limits on pages or requests | `allowed_domains` (`downloadermiddlewares/offsite.py:80-98`); `DEPTH_LIMIT`; `CLOSESPIDER_*` on pages, items, errors, time (`extensions/closespider.py:45-51`); `DOWNLOAD_MAXSIZE` 1 GiB (`default_settings.py:334`) | domain lists, URL filters, `MaxDepth`, `MaxRequests`, `MaxBodySize` (`colly.go:60-87, :118-120`) |
| Typed datasets; export formats | items as dict, `Item`, dataclass, attrs, pydantic (`docs/topics/items.rst:32-142`); JSON, JSON Lines, CSV, XML, marshal, pickle (`default_settings.py:409-418`) | **no**; `Response.Save` (`response.go:48`) |
| Delivery to external stores (pipelines, sinks); delivery guarantees | pipelines (user code); feed storages file, FTP, S3, GCS, stdout (`default_settings.py:423-431`), uploaded at the end or per batch (`docs/topics/feed-exports.rst:324-339`); a failed store is logged and counted (`extensions/feedexport.py:911-925`); guarantee: **not found** | **no** |
| Hooks, middlewares, plugins; how they are isolated | two middleware chains, pipelines, extensions, signals, add-ons; in-process on the loop thread; **no isolation** | callbacks and extension functions, in the request's goroutine; **no isolation** |
| Distributed or partitioned crawl | **no** [docs]: partition the URLs by hand across Scrapyd servers (`practices.rst:445-470`) | README lists "Distributed scraping" [claim] (`README.md:48`); the repository holds the interfaces and in-memory stores only |
| Scheduling of recurring crawls | **not found** | **no** |
| Usage or spend limits | `CLOSESPIDER_*`, `MEMUSAGE_LIMIT_MB`; spend: **no** | `MaxRequests` |
| Response cache; WARC or HAR recording; replay in tests | **yes** cache: cache-everything or RFC 2616 policy, filesystem or DBM (`extensions/httpcache.py:48, :72, :260, :318`); WARC, HAR: **not found**; spider contracts (`commands/check.py`) | cache of GETs, no expiry (`http_backend.go:131-167`); WARC, HAR: **no** |
| SSRF or egress protection | **no**: docs tell the user to validate schemes and hosts (`docs/topics/security.rst:222-225`) | **no** |
| Layered settings; operator lock | six priority levels (`settings/__init__.py:31-38`); lock: **no** | options, then environment (`colly.go:298-309`); lock: **no** |
| Metrics, tracing, run report | key-value stats dumped at close (`statscollectors.py:107`), `LogStats` each 60 s, `request_backout_seconds/*` (`core/downloader/__init__.py:322-334`), telnet console, remote-control server; tracing export: **not found** | debugger events (`debug/`), per-request `HTTPTrace` (`http_trace.go`); report: **no** |
| SDK languages; CLI; MCP server | Python; `scrapy` CLI (`commands/`); MCP server in another repository, attached through `RemoteControl` (`docs/topics/agents.rst:19-26`) | Go; `colly new` scaffolder (`cmd/colly/colly.go:68-80`); MCP: **no** |
| Memory per in-flight page and per known URL | [docs] live bodies soft-capped at 5 MB in total, "up to about twice this value" in practice (`docs/topics/settings.rst:2044-2069`); one response up to 1 GiB (`optimize.rst:260-262`). Per known URL: no figure; a 20-byte digest in a Python set | no figure; a body up to 10 MB each (`colly.go:476`); an 8-byte key per visited URL in a Go map |

---

# D. Against Goodfetch, structure only

## D1. Scrapy

| Aspect | Scrapy | Goodfetch (reported) | The difference favours |
|---|---|---|---|
| Who owns a page's path | one thread owns scheduler, slots, seen set and callbacks; no message between owners (A2) | four owners in sequence: the delivery loop's task, the `politeness-file` actor's thread, the `run-state-writer` actor's thread, blocking threads; 3 round trips to the Politeness actor and 2 writer jobs per page in the raw cell (T §4) | Scrapy for speed per core; Goodfetch for use of several cores, since fetch and analysis run on any worker (T §9) |
| Durable writes per page | none by default; with `JOBDIR`, unsynced appends and a state file at close (A2) | two writer transactions per attempt, the outcome's fsynced at the default `full` (T §6) | Scrapy for speed; Goodfetch for safety |
| A page in flight at a kill | popped and marked seen: lost (`core/scheduler.py:398-405, :485-490`) | a Lease with an epoch in the run file; a resume settles every row still leased (S §8.4) | Goodfetch for safety |
| Where a link is deduplicated | at enqueue, a set lookup on the loop thread (`core/scheduler.py:398-405`) | inside the outcome's job on the writer's thread: 9 to 10 SQL statements per new link, 2 to 3 per duplicate, committed with the page's outcome (S §5; T step 31) | Scrapy for speed; Goodfetch for safety (link and outcome commit together) |
| Frontier memory | unbounded in memory by default (`optimize.rst:74-76`) | rows in the run file; 64 requests per domain wait in memory (S §8.5) | Goodfetch for safety on long crawls; Scrapy for speed |
| Per-domain pacing | fields of an in-memory `Slot`, one timer (`core/downloader/__init__.py:511-552`) | a Permit per request: one SQLite transaction on the Politeness actor to take, one per send, one to give back, even when the store is the Run's own in-memory database (T steps 2-3, 15, 33) | Scrapy for speed; Goodfetch for capability (the default store is shared by every Run and engine of the user, T §2; Scrapy's limits are per crawler) |
| Backpressure | bytes of live responses plus total concurrency; frontier unbounded (A2) | handler concurrency, governor admissions, the gate, Limits; every channel bounded (D Q1; T §8) | Goodfetch for safety; Scrapy's byte cap is the one bound that follows handler slowness directly |
| When a slot frees | the domain's place when the download ends (`core/downloader/__init__.py:596-601`), the global place when the response leaves the middleware chain (`:318-320`); neither waits for the callback, which only the byte cap covers | the handler place and the Permit return only after the outcome's commit is acknowledged (T step 35; D Q3) | Scrapy for speed; Goodfetch for safety |
| Fair turn across domains | a scan of every slot with pending work per pop (`pqueues.py:444-450`) | three walks of the queues per admission (S §5) | neither: both are linear per admission |
| Where user code runs | callbacks, middlewares and pipelines inline on the loop thread, free to reach `crawler.engine` (A4) | a handler in the program's process, asked over the Connection under a Lease; its writes staged and committed with the attempt (D Q3 step 11; U §4) | Scrapy for speed and for capability today (anything can be replaced); Goodfetch for safety (isolation, atomic outputs) |
| Extension seams | class paths in settings, two ordered chains, signals (A2) | contributions listed at the composition root; Plugins and Hook stages unbuilt by ticket state (U §3, §4) | Scrapy for capability today |
| Choice of fetcher | by scheme, or by name per request; no automatic choice (`core/downloader/handlers/__init__.py:182-207`) | Fetch tiers behind one driver; `auto` learns per Label and domain by sample comparison (T §2, §8; D §2 `tier_choice.rs`) | Goodfetch for capability |
| Retry | a copy rescheduled with no wait (A4) | the outcome's retry rule with per-domain backoff classes and `Retry-After` refusals (D §2 `delivery/politeness.rs`, Q1) | Goodfetch for capability and safety |
| Parsing | in the user's callback, on the loop thread | a Page analysis on blocking threads under one permit per core, with the HTTP admission held through it (T steps 18-21, §10a) | Goodfetch for speed across cores; Scrapy has no hop |
| Settings | six priority levels, no lock (`settings/__init__.py:31-38`) | layered Settings with lock, cap and expose (U §3) | Goodfetch for safety |

## D2. Colly

| Aspect | Colly | Goodfetch (reported) | The difference favours |
|---|---|---|---|
| Unit of concurrency | a goroutine per request, started at the link (`colly.go:659-661`); no admission step | a task per attempt, spawned by the delivery loop after a Permit, a Usage charge and a committed claim (D Q1) | Colly for speed; Goodfetch for safety |
| Bound on work in flight | none unless a `LimitRule` matches (B2) | four bounds checked before each spawn (D Q1) | Goodfetch for safety |
| Seen set | a 64-bit hash in a map; test and set in two steps (`colly.go:778-786`) | exact identity in the run file's `visited` tables, decided and recorded in one writer job (S §3, §6) | Colly for speed; Goodfetch for safety |
| Per-domain limit | a channel per rule, with a sleep that holds the place (`http_backend.go:170-181`) | a Permit per domain key (registrable domain under the Public Suffix List) with pace, backoff and a ceiling after a 429 (S §8.5; T step 15) | Goodfetch for capability; Colly for speed |
| State | none on disk (B2) | the run file and the Politeness file (T §6) | Colly for speed; Goodfetch for capability (resume) and safety |
| Parse | one goquery tree per page, selectors run inline; a second parse for XPath (`colly.go:1165, :1209`) | one streaming pass when the document allows it, else a tree, off the task's thread (T step 20) | Goodfetch for speed on large pages; Colly has no hop |
| Failure of user code | a panic ends the process (B4) | the handler is another process under a Lease; a lost Lease ends as `handler_lost` and is retried or failed (S §8.4). Inside the engine a panicked attempt leaves its Permit, handler place and leased row held until the Run ends (D Q4) | Goodfetch for safety, with that one reported gap |
| Central type | `Collector`: 1,583 lines hold the whole path | `delivery.rs` 2,051 and `delivery/attempt.rs` 1,614 lines along one work item's path (D §2) | neither |

---

# Not verified

- Nothing was built or run: no figure is measured. Both performance claims are unverified.
- Scrapy's dependencies are outside the repository and were not read: queuelib (what a disk queue's push and pop write, and whether a pop is durable before the download starts), w3lib's `canonicalize_url`, parsel, Protego, Twisted's agent and resolver. "A request in flight at a kill is lost" rests on Scrapy's own calls (`_dqpop` returns the request; nothing puts it back) and on its docs' warning, not on queuelib's code.
- Scrapy read by outline only: `crawler.py` outside `:118-172, :315-432, :860-915`; `handlers/http11.py` outside `:223-300`; `_httpx.py`, `_aiohttp.py`, `http2.py`, `_base_streaming.py`; `extensions/feedexport.py`, `extensions/httpcache.py`, `extensions/remote_control.py`; the media pipelines; `spiders/crawl.py`. Feed delivery is described from the docs and from `_close_slot`'s log lines.
- Whether the default HTTP/1.1 handler copies a body between socket and `Response`: not read.
- Scrapy's MCP server, agent plugin, scrapy-playwright and Scrapyd are other repositories: not read.
- `extras/qps-bench-server.py` and `qpsclient.py`: not read.
- Colly: `unmarshal.go`, `htmlelement.go`, `xmlelement.go`, `debug/`, `http_trace.go`, `response.go` and `context.go` read by function list only; `_examples/` by folder names. Go's `net/http` (connection reuse, HTTP/2) is the standard library, not in the repository. External storage back ends behind the two interfaces: not in the repository.
- Colly's "per rule, not per domain" cap and "the delay holds the response" are read from `http_backend.go:61-72, :117-129, :170-181`; no test was run to confirm either.
- Goodfetch's side is taken from the review's reports as written; I opened none of Goodfetch's code.
