# Competitors: Crawlee for JavaScript and Crawlee for Python

Read 2026-11-10 from the clones under `/mnt/HC_Volume_107255002/review-clones/`. Nothing was built or run; every count is read from code. **LSP:** `documentSymbol` on a clone's `.ts` file answered "No LSP server available for file type: .ts"; all reading is `rg` and Read. **Disclosure:** beside the commands the brief lists, I printed ranges of clone files with `sed -n`, `cat -n` and `awk` in Bash, read-only, and used `python3` for one sum and to correct line numbers in this file; no code of a clone was executed.

**Citations.** `JS:` = `apify/crawlee@v3.18.2:packages/`; `PY:` = `apify/crawlee-python@v1.11.1:src/crawlee/`; `JSdocs:`, `PYdocs:` = each repository's `docs/`. Short names: `bc.ts` = `JS:basic-crawler/src/internals/basic-crawler.ts`; `ap.ts` = `JS:core/src/autoscaling/autoscaled_pool.ts`; `rp.ts`, `rq2.ts` = `JS:core/src/storages/request_provider.ts`, `request_queue_v2.ts`; `msrq.ts` = `JS:memory-storage/src/resource-clients/request-queue.ts`; `hc.ts` = `JS:http-crawler/src/internals/http-crawler.ts`; `brc.ts` = `JS:browser-crawler/src/internals/browser-crawler.ts`; `bp.ts` = `JS:browser-pool/src/browser-pool.ts`; `sp.ts` = `JS:core/src/session_pool/session_pool.ts`; `bc.py` = `PY:crawlers/_basic/_basic_crawler.py`; `fsrq.py` = `PY:storage_clients/_file_system/_request_queue_client.py`; `trm.py` = `PY:request_loaders/_throttling_request_manager.py`. Goodfetch's side is cited as reports, not verified by me: **H** `traces/http-tier-page.md`, **B** `traces/browser-tier-page.md`, **D** `code/crawl-delivery.md`, **S** `code/page-sessions.md`, **U** `understanding.md`.

Claims are marked **[code]**, **[docs]** or **[claim]**.

---

## A. Crawlee for JavaScript

### A1. Identity

| | |
|---|---|
| Repository, tag, commit | `apify/crawlee`, `v3.18.2`, `78da0622762e1b569b5cb0b56e8eb06a0a010d93`, committed 2026-09-29T09:58:33Z |
| Version, licence, language | 3.18.2 (`lerna.json`); Apache-2.0 (`package.json`); TypeScript on Node.js ("requires Node.js 16 or higher", `README.md`) |
| Size | 38,993 lines of `.ts` under `packages/*/src` (18 packages; `core` 14,469, `utils` 3,739, `memory-storage` 3,266, `playwright-crawler` 3,237, `browser-pool` 3,218, `basic-crawler` 2,297) |
| What it says it is | "A web scraping and browser automation library" (`README.md`) |

### A2. How it is built

- **Process model [code].** One Node.js process, one event loop. No `worker_threads` in `packages/*/src`; `child_process` appears only in the CLI and the system-information readers. Browsers are child processes started by Playwright or Puppeteer. Several processes can share a queue only when the user starts them (`JSdocs:guides/parallel-scraping/parallel-scraping.mdx`).
- **Main types [code].**
  - `BasicCrawler` (`bc.ts:494-2169`: 1,676 lines, about 51 methods and 40 fields). It owns the `AutoscaledPool`, the `SessionPool`, the request manager, `Statistics`, the `Router`, a robots.txt LRU of 1,000 (`:708`), a `Map` of each domain's last access (`:554`), the live crawling contexts (`:574`), and the policy for retries, depth, limits and skips. One method, `_runTaskFunction` (`:1601-1747`), is the unit's whole life.
  - Subclasses override `_runRequestHandler`: `HttpCrawler` (`hc.ts:334`, 1,086 lines) → `CheerioCrawler`, `JSDOMCrawler`, `LinkeDOMCrawler`, `FileDownload`; `BrowserCrawler` (`brc.ts:314`, 907 lines) → `PlaywrightCrawler` → `AdaptivePlaywrightCrawler`; `PuppeteerCrawler`; `StagehandCrawler`.
  - `AutoscaledPool`, `Snapshotter`, `SystemStatus` (`JS:core/src/autoscaling/`).
  - `RequestProvider` (abstract, 1,105 lines) → `RequestQueue` (`rq2.ts`, with request locking, the default: `bc.ts:2110-2122`) and `RequestQueueV1`; `RequestList`, `SitemapRequestList`, `RequestManagerTandem`.
  - `StorageClient` (an interface) → `MemoryStorage`, the only client in the repository.
  - `SessionPool`/`Session`; `BrowserPool`/`BrowserController`/`BrowserPlugin`; `ProxyConfiguration`.
- **Concurrency [code].** Promises on the event loop. The pool starts a task while `currentConcurrency < desiredConcurrency` (`ap.ts:503`). Serial sections on the unit's path: an `AsyncQueue` mutex around the queue's head listing (`msrq.ts:61, :244`), one per request file (`JS:memory-storage/src/fs/request-queue/fs.ts:14`), one around `SessionPool.getSession` (`sp.ts:306`), `pLimit(1)` around `BrowserPool.newPage` (`bp.ts:339, :459`), and a `proper-lockfile` lock per file write (`JS:memory-storage/src/background-handler/fs-utils.ts:69-92`). No channel; no bound other than the pool's concurrency.
- **State [code].** Memory, mirrored to `./storage`: one JSON file per request (`fs.ts:27`), one per Dataset item, key-value records. `persistStorage` and `purgeOnStart` default to true (`JS:core/src/configuration.ts:292-299`). The session pool, the statistics and `useState` are saved on a `persistState` event every 60 s (`sp.ts:361-382`; `configuration.ts:297`). **A crash loses** up to 60 s of those three, the per-domain delay map and the robots cache; the request files stay.
- **Extension [code].** Subclassing; `preNavigationHooks`, `postNavigationHooks`, `errorHandler`, `failedRequestHandler`; a `Router` by label; a pluggable `httpClient` (`bc.ts:701`), `StorageClient` and browser plugin; browser-pool hooks at six points (`bp.ts:373-378`); `use(extension)`, which overwrites the crawler's own fields (`hc.ts:474-506`). All in the same process, with no isolation.

### A3. One unit end to end

**`CheerioCrawler`, one request** (default `MemoryStorage`, persisted):

1. `AutoscaledPool._maybeRunTask` checks stop, desired concurrency and `SystemStatus.getCurrentStatus()`, asks `isTaskReadyFunction`, then calls `runTaskFunction` and schedules itself again with `setImmediate` (`ap.ts:486-574`).
2. `_runTaskFunction` awaits `fetchNextRequest` (`bc.ts:1605`). `RequestQueue.ensureHeadIsNonEmpty` refills the head when at most one ID is left: `listAndLockHead` of 25 (`rq2.ts:26, :319-327, :350`).
3. In `MemoryStorage`, under the queue's mutex, the listing walks **every key of the `requests` Map from the start**, skipping handled entries, re-reading each candidate's file and writing its lock as a timestamp in `orderNo` (`msrq.ts:252-281`). **Durable write 1 (lock).**
4. `getOrHydrateRequest` prolongs the lock, **durable write 2**, then reads the request (`rq2.ts:484-492`; `msrq.ts:327-330`).
5. `sessionPool.getSession()` (`bc.ts:1613`): a new `Session` while the pool holds fewer than 1,000, else a random one (`sp.ts:317-327`).
6. `delayRequest`: if the domain was accessed less than `sameDomainDelaySecs` ago, a `setTimeout` reclaims the request later and the task ends (`bc.ts:1559-1595, :1623`). Default 0.
7. robots.txt, when enabled (`bc.ts:1627-1639`). The context is built with `pushData` bound straight to the Dataset (`:1651-1672`).
8. `HttpCrawler._runRequestHandler` (`hc.ts:511`): proxy for the Session; `_handleNavigation` runs hooks, merges cookies and calls `httpClient.stream` under the navigation timeout (`hc.ts:625-652, :935-958`). A post-navigation hook refuses unsupported content types (`:914-930`).
9. `_parseResponse` (`hc.ts:748-792`) → `CheerioCrawler._parseHTML`: the body is read into one string, then **parsed twice**, `parseDocument` and `cheerio.load` (`JS:cheerio-crawler/src/internals/cheerio-crawler.ts:181-190`). On the event loop.
10. A blocked status (401, 403, 429) retires the Session and throws (`hc.ts:546-548`; `bc.ts:1433-1438`). Cookies go to the Session. A redirect outside the enqueue strategy skips the request (`hc.ts:556-568`).
11. The user's handler runs under its timeout (`hc.ts:586-592`). `enqueueLinks` filters by robots.txt, strategy and patterns, then `addRequestsBatched` (`JS:core/src/enqueue_links/enqueue_links.ts:387-459`): a lookup in two client caches, then `batchAddRequests`, which writes one file per new request, each awaited in turn (`rp.ts:349-374`; `msrq.ts:446-470`). **Durable write per link.** `pushData` writes one file per item, at once.
12. `markRequestHandled` → `client.updateRequest` (`bc.ts:1685-1691`; `rp.ts:670`; `msrq.ts:540`). **Durable write 3 (handled).** `session.markGood()`.
13. `finally`: `_cleanupContext`; a lock still held is deleted (`bc.ts:1733-1746`). `setImmediate(_maybeRunTask)` (`ap.ts:574`).

There is no hand-off between tasks, threads or processes: one promise chain, with file I/O on libuv's pool. Each write is `writeFile` under a file lock, with no temporary file and no fsync (`fs-utils.ts:44-67`).

**What is persisted when, per request:** its file at enqueue (in the parent page's handler); the lock at the head listing; the prolonged lock at the fetch; `handledAt` at the end. Dataset items and new requests are on disk as soon as the handler's call returns, before the request is marked handled. The queue's metadata file is written only in debug mode (`fs-utils.ts:31-33`; `JS:memory-storage/src/memory-storage.ts:74-78`).

**A retry** (`_requestFunctionErrorHandler`, `bc.ts:1881-1941`): `errorHandler`, a Session rotation for a `SessionError`, `retryCount++`, `reclaimRequest` (a write, then the lock's deletion, `rq2.ts:286-307`). It repeats steps 2 to 12 whole: fetch, parse and handler. What the failed handler pushed or enqueued stays. After 3 retries (10 Session rotations are counted apart, `bc.ts:646-648`) the request is marked handled as failed and `failedRequestHandler` runs.

**`PlaywrightCrawler`, one request.** Steps 1 to 7 as above, then:

8. `BrowserCrawler._runRequestHandler` (`brc.ts:520`): `browserPool.newPage` (`:551`), serialized by `pLimit(1)`. It picks the first active browser with fewer than 20 open pages, or launches one (`bp.ts:461-467, :764-780`).
9. A launch runs the pre-launch hooks: the crawler takes **a Session for the browser** and its proxy (`brc.ts:751-777`), a fingerprint is generated or read from an LRU keyed by Session ID (`JS:browser-pool/src/fingerprinting/hooks.ts:21-40`); then `launchPersistentContext`, one context per browser unless `useIncognitoPages` (`JS:browser-pool/src/playwright/playwright-plugin.ts:73-76, :122-126`). The first launch starts a second browser only to read its version (`:171-179`).
10. `browser.newPage` under a 15 s timeout (`bp.ts:588-592`); the browser retires once it has opened 100 pages (`:600-602`); the fingerprint is injected once per context (`hooks.ts:88-102`).
11. The context's Session becomes the browser's own (`brc.ts:628-630`); the one drawn at step 5 is dropped.
12. `_handleNavigation`: hooks, cookies set on the context, `gotoExtended` → `page.goto` (`brc.ts:653-680`; `JS:playwright-crawler/src/internals/utils/playwright-utils.ts:242`). A blocked status throws; cookies are read back into the Session (`brc.ts:565-574`).
13. The handler runs; `enqueueLinks` reads `a` elements in the page (`brc.ts:849-853`).
14. `markRequestHandled`, then `page.close()` awaited on the request's path, bounded at 5 s (`brc.ts:460-468`; `bp.ts:29`).

How many protocol commands a page costs is Playwright's matter, not in this repository.

### A4. What makes it fast or capable, and its weak points

**Structural choices.**

- **No hand-off per unit [code].** Queue, session, fetch, parse, handler and storage calls are one chain in one process; the handler is a local function (A3).
- **Concurrency follows the host [code].** Section C2.
- **The queue's head is fetched ahead in batches of 25** and requests are cached client-side (LRU of 2,000,000 entries, `rq2.ts:17`), so most `addRequest` calls for a known URL return without reaching the storage (`rp.ts:241-255`).
- **One storage interface** stands between the crawler and its storage; the local client is the only one in the repository, and the queue's code names a hosted one by its API behaviour (`rq2.ts:164-186`). Request locking lets several clients drain one queue (`rq2.ts:342-353`).
- **Every awaited stage has a timeout [code]:** queue operations are retried three times under an internal timeout of at least 5 minutes (`bc.ts:761-762, :1836-1854`), navigation and handler each under their own, and a page's close under 5 s, so one stuck unit does not hold its place for ever.
- **HTTP and browser behind one handler shape,** and a crawler that learns which to use (`JS:playwright-crawler/src/internals/adaptive-playwright-crawler.ts:373-468`).
- **Blocking is handled by default:** Sessions with an error score, usage and age limits (`JS:core/src/session_pool/session.ts:173-181`), proxy tiers learned per hostname (`JS:core/src/proxy_configuration.ts:127-173`), browser fingerprints on by default (`bp.ts:379`).

**Weak points its own code or docs show.**

- **A central class** of 1,676 lines, extended by an inheritance chain of up to four classes (`BasicCrawler` → `BrowserCrawler` → `PlaywrightCrawler` → `AdaptivePlaywrightCrawler`); `use()` overwrites its fields by name. `TODO(v4)` notes mark casts and compatibility shims (`bc.ts:695`).
- **The local queue's head listing is linear in all requests ever added [code].** `listAndLockHead` iterates the Map from its first key at every refill (`msrq.ts:252`), so a crawl of N requests walks about N²/50 entries in total. The docs say the queue "is not optimized for adding or removing numerous URLs in a batch" (`JSdocs:guides/request_storage.mdx:109`).
- **Four file writes per request, none synced or atomic [code]** (A3); a file that does not parse is dropped at restore with a warning (`JS:memory-storage/src/cache-helpers.ts:332-342`).
- **Memory grows with every URL [code]:** one Map entry and one file object per request for the crawl's life (`msrq.ts:64`); a request's JSON stays cached 60 s after its last use (`fs.ts:78-87`); two arrays of 1,000,000 slots are allocated per queue (`JS:core/src/storages/request_dedup_cache.ts:19-21`); `domainAccessedTime` has no bound.
- **Outputs are not tied to the request's outcome [code]:** `pushData` and `enqueueLinks` write during the handler (`bc.ts:1657-1668`); only `AdaptivePlaywrightCrawler` stages them (`adaptive-playwright-crawler.ts:470-486`).
- **Parsing runs on the event loop,** twice per page for Cheerio; the event-loop signal then lowers concurrency (C2).
- **All page openings pass one limiter [code]** (`bp.ts:339`), launches included; the comment calls it "necessary" (`:458`).
- **A Session is drawn per request and discarded** on the browser path (A3 step 11).
- **Politeness is thin [code]:** no per-domain concurrency; the same-domain delay re-queues by timer; robots.txt off by default; Crawl-delay never read (section D).
- **Docs and code disagree:** the guide names one `entries.json` per queue (`JSdocs:guides/request_storage.mdx:33`); the code writes one file per request. The guide gives `desiredConcurrencyRatio` 0.95 (`JSdocs:guides/scaling_crawlers.mdx:68`); the code 0.9 (`ap.ts:253`).

### A5. Its own performance claims

- **[claim]** "With just 4 GBs of memory and a single CPU core, you can scrape 500 or more pages a minute! (assuming each page contains approximately 400KB of HTML)" (`JSdocs:guides/cheerio_crawler.mdx:50`). No machine, site, settings or date.
- **[claim]** "blazing fast in real world usage" (`JSdocs:quick-start/index.mdx:135`). No figure.
- No benchmark folder in the repository.

---

## B. Crawlee for Python

### B1. Identity

| | |
|---|---|
| Repository, tag, commit | `apify/crawlee-python`, `v1.11.1`, `6ffb48fe414a6c1d819a6bfad870a20ab73dfbec`, committed 2026-11-05T14:35:51Z |
| Version, licence, language | 1.11.1; Apache-2.0; Python ≥ 3.10 (`pyproject.toml`) |
| Size | 34,439 lines of `.py` under `src/crawlee` |
| What it says it is | "a web scraping and browser automation framework" (`AGENTS.md`); "Crawlee for Python" (`pyproject.toml`) |

### B2. How it is built

- **Process model [code].** One process, one `asyncio` loop. `asyncio.to_thread` carries file I/O and HTML parsing (`PY:crawlers/_parsel/_parsel_parser.py:27`; `PY:crawlers/_beautifulsoup/_beautifulsoup_parser.py:30`). Browsers are Playwright's child processes.
- **Main types [code].**
  - `BasicCrawler` (`bc.py:252-1898`, 58 methods) owns the request lifecycle, the `AutoscaledPool`, retries, Sessions and the router.
  - A **`ContextPipeline`** of middlewares replaces the JS port's overrides: each is an async generator that enriches the context before its `yield` and cleans up after (`PY:crawlers/_basic/_context_pipeline.py:57-146`). `AbstractHttpCrawler` composes seven steps (`PY:crawlers/_abstract_http/_abstract_http_crawler.py:122-128`); `PlaywrightCrawler` seven (`PY:crawlers/_playwright/_playwright_crawler.py:206-214`).
  - Three tiers of storage: `RequestQueue`, `Dataset`, `KeyValueStore` (thin: `PY:storages/_request_queue.py` is 396 lines) over a `StorageClient` with four implementations: file system (default), memory, SQL (SQLite, PostgreSQL, MySQL), Redis (`AGENTS.md`; `PYdocs:03_concepts/12_storage_clients.mdx`).
  - `RequestManager` wrappers: `RequestManagerTandem`, `SitemapRequestLoader`, **`ThrottlingRequestManager`** (723 lines).
  - `HttpClient` (abstract): `ImpitHttpClient` (default, `bc.py:410`), `HttpxHttpClient`, `CurlImpersonateHttpClient`.
  - A global `service_locator` for the configuration, the event manager and the storage client.
- **Concurrency [code].** One orchestrator task loops: finished? overloaded? at desired concurrency? task ready? then `asyncio.create_task` per unit, else a wait of at most 0.5 s (`PY:_autoscaling/autoscaled_pool.py:214-247`). One `asyncio.Lock` per queue guards every queue operation of the file-system client (`fsrq.py:107`).
- **State [code].** File-system client: one JSON file per request, written by temporary file and rename, with no fsync (`PY:_utils/file.py:39-63`); the order, the in-progress set and the handled set live in memory as a `RequestQueueState` of unique-key strings (`fsrq.py:39-58`), saved whole to a key-value record at each `PERSIST_STATE`, every minute (`PY:_utils/recoverable_state.py:175-194`). **A crash loses** that minute; at the next open the request files are read back, handled ones recognised by `handled_at`, in-progress ones made pending (`fsrq.py:801-827`). The session pool is not persisted by default (`PY:sessions/_session_pool.py:43`).
- **Extension [code].** Pipeline middlewares, navigation hooks, router by label, `HttpClient`, `StorageClient`, browser plugins, an OpenTelemetry instrumentor (`PY:otel/crawler_instrumentor.py`). In-process.

### B3. One unit end to end (`ParselCrawler` on the file-system client)

1. The orchestrator creates a worker task (`autoscaled_pool.py:237`).
2. `__run_task_function`: `fetch_next_request` (`bc.py:1485`) pops the client's in-memory cache of pending requests, refilled from files up to 100,000 when empty, and marks the key in progress **in memory only** (`fsrq.py:470-492, :712-748`).
3. robots.txt when enabled; Session (`get_session` fills the pool to 1,000 Sessions, then builds a list of them to pick one, `sessions/_session_pool.py:189, :240, :248`); proxy.
4. A `RequestHandlerRunResult` is created: the context's `add_requests`, `push_data` and key-value writes **record into it** (`bc.py:1509-1520`).
5. The pipeline: `http_client.crawl` (`_abstract_http_crawler.py:274-294`); status check, where a 429 from a domain under a `ThrottlingRequestManager` defers the request without counting a retry (`:313-318`; `bc.py:1663-1672`); parse in a thread; blocked-content check; the user's handler under its timeout (`bc.py:1674-1685`).
6. `_commit_request_handler_result` (`bc.py:1419-1429`): the recorded `add_requests` (one atomic file write per new request and one metadata file write per batch, `fsrq.py:385, :441`), then `push_data`, then key-value changes: separate writes, in that order.
7. `mark_request_as_handled`: the request file rewritten with `handled_at`, the metadata file rewritten (`fsrq.py:495-534`). `session.mark_good()`.
8. Deferred cleanups (a browser page's close) run in `finally` (`bc.py:1638-1643`).

Hand-offs: orchestrator → worker task; worker → thread for each file operation and for the parse. **A retry** reclaims the request (file and metadata rewritten, `fsrq.py:579-585`) and repeats steps 2 to 7; the failed attempt's recorded outputs are dropped, never written.

### B4. What makes it capable, and its weak points

- **Staged handler outputs for every crawler [code]** (B3 steps 4 and 6): a failed handler leaves nothing behind. The commit is several writes, not one transaction.
- **A composable pipeline** in place of overrides; OpenTelemetry wraps each middleware (`_context_pipeline.py:24-25`).
- **Per-domain backoff exists:** 429 with exponential backoff from 2 s to 60 s, `Retry-After`, robots.txt Crawl-delay, the longest-waiting domain first, an error once a domain has stalled 15 minutes (`trm.py:97-99, :385, :474, :615-616`). It applies **only to domains listed by hand**, each given its own sub-queue (`trm.py:106-111`).
- **Storage clients that several processes can share:** SQL claims rows with `FOR UPDATE SKIP LOCKED` and a 300 s block (`PY:storage_clients/_sql/_request_queue_client.py:98, :444-459`); Redis uses Lua scripts.
- **Weak points [code].** The file-system queue rewrites its metadata file on every add, handle, reclaim and read (`fsrq.py:441, :466, :528, :585, :621`), all under one lock. `get_session` is linear in the pool's size per request. One HTTP client object is kept per proxy URL in an unbounded dict (`PY:http_clients/_impit.py:163, :389`). A browser's pages share one context by default, and each request adds its Session's cookies to that shared context (`_playwright_crawler.py:373-375, :593-595`). The SQL key is 60 bits of a SHA-256 (`_sql/_request_queue_client.py:778-780`). The docs state "The `FileSystemStorageClient` is not safe for concurrent access from multiple crawler processes" and "Crawlee doesn't block requests to private, loopback, or link-local addresses" (`PYdocs:03_concepts/12_storage_clients.mdx`; `PYdocs:04_guides/11_secure_scraping.mdx`).

### B5. Its own performance claims

None found: no figure in `README.md` or `docs/`, no benchmark folder.

---

## C. The brief's questions

**C1. One request end to end; what is persisted when; what a retry repeats.** A3 and B3.

**C2. Autoscaling.**

| | JS | Python |
|---|---|---|
| Memory | used bytes of the process and its children against 25 % of total memory by default; a sample is overloaded above 90 % of that (`JS:core/src/autoscaling/memory_load_signal.ts:98-104`; `configuration.ts:293`; `JS:core/src/events/local_event_manager.ts:104-110`) | same ratios (`PY:configuration.py:138, :188`) |
| Event loop | a 0.5 s timer; overloaded when it fires more than 50 ms late (`JS:core/src/autoscaling/event_loop_load_signal.ts:41-43`) | same (`PY:_autoscaling/snapshotter.py:51`; `configuration.py:150`) |
| CPU | once a second; overloaded above 95 % (`configuration.ts:292, :298`) | same (`configuration.py:124`) |
| Client | the **storage client's** own rate-limit errors, more than 3 new ones a second (`JS:core/src/autoscaling/client_load_signal.ts:21-49`); not the target site's | threshold 1 (`configuration.py:162`) |
| Overloaded when | the time-weighted share of overloaded samples passes 0.2 (memory), 0.6 (event loop), 0.4 (CPU), 0.3 (client), over 5 s to start a task and over 30 s to scale (`JS:core/src/autoscaling/system_status.ts:167-171`; `snapshotter.ts:156`) | same (`PY:_autoscaling/system_status.py:43-47`) |
| How it moves | every 10 s: +5 % when idle and at least 90 % of desired is in use, −5 % when overloaded (`ap.ts:253-259, :599-676`) | same (`autoscaled_pool.py:47-60, :185-203`) |
| Defaults | min 1, max 200, starts at min, tasks per minute unlimited (`ap.ts:250-263, :284`) | min 1, max 100, starts at 10; a browser crawler starts at 1 (`PY:_types.py:108-111`; `_playwright_crawler.py:224-225`) |

**C3. Session pool and browser pool (JS).** Pool of 1,000 Sessions; a Session ends after 50 uses, 3,000 s, or an error score of 3 (`JS:core/src/session_pool/consts.ts:3`; `session.ts:174-181`). **One Session per browser**, taken at launch; when it retires, its browser retires (`brc.ts:779-797`). A browser holds one persistent context, at most 20 open pages, and retires after 100 pages, after a failed `newPage`, or after 10 s with no page; a retired browser closes when empty (`bp.ts:368-372, :406-417, :782-805`). Fingerprints: on by default, one per Session or proxy, cached in an LRU of 10,000 (`bp.ts:897`), user agent and viewport set at launch, the rest injected. Python: same pool numbers (`PY:browsers/_browser_pool.py:56`; `PY:browsers/_playwright_browser_controller.py:61-62`), but a Session is not bound to a browser.

**C4. v4.** The tag holds no v4 notes and no branch description: `MIGRATIONS.md` and `docs/upgrading/` stop at v3. Fifteen `TODO` comments name v4 or 4.0: removing `got` compatibility from the HTTP client types (`JS:core/src/http_clients/base-http-client.ts:51, :79`), `p-limit` v5 (`bp.ts:457`), the request manager's cast (`bc.ts:695`), dead code in `CheerioCrawler` (`cheerio-crawler.ts:215`).

**C5. How the ports share or duplicate design.** No shared code. Same concepts, names, defaults and algorithms: `BasicCrawler`, `AutoscaledPool` and its thresholds, `SessionPool` numbers, `BrowserPool` numbers, blocked selectors, tiered proxies, the adaptive crawler. Where Python differs by structure: the `ContextPipeline`; staged outputs everywhere; queue logic moved from the storage class into each storage client, with no locking protocol in the interface (`PY:storage_clients/_base/_request_queue_client.py`: ten methods); SQL and Redis clients; the `ThrottlingRequestManager`; `impit` as the default HTTP client where JS defaults to `got-scraping`; OpenTelemetry; an LLM extraction crawler; `retry_on_blocked` on by default (`bc.py:296`; JS off, `bc.ts:661`). Where JS has more: Puppeteer, JSDOM and LinkeDOM crawlers, `sameDomainDelaySecs`, request locking in the local queue, cookie-modal and Cloudflare helpers.

---

## D. Feature checklist

| Feature | Crawlee JS | Crawlee Python |
|---|---|---|
| Resume after a clean stop | **yes.** SIGINT pauses the pool and persists; "To resume, do: CRAWLEE_PURGE_ON_START=0" (`bc.ts:1029-1035`); the queue's files are read back (`cache-helpers.ts:271-371`). Storage is purged at start by default | **yes**, with `purge_on_start=False` (`PYdocs:04_guides/06_stopping_and_resuming.mdx`; `fsrq.py:801-827`) |
| Resume after a process kill, every page still crawled once | **partial.** Requests survive; locked ones wait for their lock's expiry (`msrq.ts:239-240`). At least once: outputs are written before `markRequestHandled` (`bc.ts:1668, :1685`), so a page killed between is crawled again. Writes are neither atomic nor synced | **partial.** In-progress requests become pending (`fsrq.py:810-814`). At least once: results commit, then the handled mark, as separate writes (`bc.py:1538-1542`). Atomic rename, no fsync |
| Where the frontier and the seen set live; what bounds their memory | A Map entry and a JSON file per request ever added (`msrq.ts:64`); client caches of 2,000,000 (LRU) and 1,000,000 slots. **No bound** on the Map | In-memory dicts and sets of unique keys plus a file per request (`fsrq.py:39-58`); pending cache ≤ 100,000 (`:87`). **No bound.** SQL: rows. Redis: list, hash, set |
| Exact duplicate check (no probabilistic filter) | **partial.** No filter, but identity is the first 15 base64 characters of a SHA-256 of `uniqueKey` (`JS:core/src/storages/utils.ts:117-121`) | File system: **yes**, full strings in memory (`fsrq.py:335-336`), file names 15 hex digits (`:833-846`). SQL: 60-bit hash. Redis: a set by default, a Bloom filter as an option (`PY:storage_clients/_redis/_request_queue_client.py:59-63, :94`) |
| URL normalization; learned or configurable equivalence rules; trap detection | **partial.** `normalizeUrl` of `@apify/utilities`, rules not in the repository (`JS:core/src/request.ts:426`); `uniqueKey`, `keepUrlFragment`, `useExtendedUniqueKey`, `transformRequestFunction`. Learned rules, trap detection: **not found** | **partial.** Lower-case, `utm_*` removed, query sorted, trailing slash and fragment removed (`PY:_utils/requests.py:16-47`). Learned rules: **not found.** Traps: the docs point to depth and request caps (`11_secure_scraping.mdx`) |
| robots.txt obeyed by default; Crawl-delay | **no** by default (`bc.ts:662`). Crawl-delay: **no**, only `isAllowed` and sitemaps are read (`JS:utils/src/internals/robots.ts:44`) | **no** by default (`bc.py:306`). Crawl-delay: **partial**, only for listed domains (`bc.py:1802-1805`) |
| Per-domain concurrency and delay; default values | **partial.** `sameDomainDelaySecs`, default 0 (`bc.ts:647`). Per-domain concurrency: **not found** | **partial.** Delay for listed domains only (`trm.py:97-99`). Per-domain concurrency: **not found** |
| Politeness shared across processes or machines | **no**: a Map in the process (`bc.ts:554`) | **no**: in-process state (`trm.py:138`) |
| Adaptive throttling or backoff on 429 and Retry-After | **no.** 429 retires the Session and retries (`consts.ts:1`). `Retry-After`: **not found** | **yes, opt-in** (`trm.py:385`; `bc.py:1709-1757`) |
| Fair scheduling across domains | **no**: FIFO with a forefront | **partial**: among listed domains (`trm.py:615-616`) |
| Retries; what a failed handler repeats | 3 retries, 10 Session rotations (`bc.ts:646-648`); fetch, parse and handler repeat; outputs already written stay | Same counts (`bc.py:291-293`); staged outputs are discarded |
| HTTP fetching and browser fetching in one crawl; automatic choice between them | **yes.** `AdaptivePlaywrightCrawler`: logistic regression on URL similarity per label; a share of requests (0.1 by default) runs both ways and compares pushed items (`adaptive-playwright-crawler.ts:319, :341-349, :373-468`) | **yes** (`PY:crawlers/_adaptive_playwright/`) |
| Headless browser crawling: which browsers, through what | Chromium, Firefox, WebKit through Playwright; Chrome through Puppeteer (`JS:browser-crawler/src/internals/browser-launcher.ts:78`; `JS:puppeteer-crawler/`); Camoufox [docs] (`JSdocs:guides/avoid_blocking.mdx:61`) | Chromium, Firefox, WebKit through Playwright |
| TLS and HTTP fingerprint impersonation | **yes.** `got-scraping` by default (its TLS behaviour is not in the repository); `ImpitHttpClient` emulating Chrome or Firefox, HTTP/3 (`JS:impit-client/src/index.ts:19-22`) | **yes.** `impit` by default; `curl-impersonate`; `httpx` with generated headers |
| Stealth, fingerprint control, CAPTCHA or challenge handling | Fingerprints by default (`bp.ts:379`); block selectors (`JS:utils/src/internals/blocked.ts:1-10`); `handleCloudflareChallenge` (`playwright-utils.ts:734`). CAPTCHA solver: **not found** | Fingerprint generator, block selectors (`PY:_utils/blocked.py`). Solver: **not found** |
| Proxy rotation, session pool, sticky sessions | **yes** (`proxy_configuration.ts:127-173`; `sp.ts`) | **yes** (`PY:proxy_configuration.py:71-73`) |
| Ad and tracker blocking; consent prompts | **partial**: helpers a handler calls, `blockRequests` by URL pattern and `closeCookieModals` through an optional package (`playwright-utils.ts:292, :664-685`) | **partial**: `block_requests` (`PY:crawlers/_playwright/_utils.py:128`). Consent: **not found** |
| Main-content extraction; Markdown output | **no**: `htmlToText` only (`JS:utils/src/internals/cheerio.ts:44`) | **no**: `html_to_text` only |
| Structured extraction by CSS or XPath; by a model (LLM) | CSS through Cheerio, JSDOM or the page; LLM through `StagehandCrawler` (`JS:stagehand-crawler/README.md`) | CSS and XPath (Parsel, BeautifulSoup); LLM through `PydanticAiCrawler`, "experimental" (`PY:crawlers/_pydantic_ai/_pydantic_ai_crawler.py:35-47`), and Stagehand |
| Sitemaps; feeds; revisit or continuous crawling | Sitemaps **yes** (`JS:core/src/storages/sitemap_request_list.ts:135`). Feeds, revisit: **not found**; `keepAlive` only | Sitemaps **yes** (`PY:request_loaders/_sitemap_request_loader.py:104`). Feeds, revisit: **not found** |
| Scope, depth, budgets, limits on pages or requests | Strategies (same hostname by default, `enqueue_links.ts:322-324`), globs, regexps, `maxCrawlDepth`, `maxRequestsPerCrawl` ("might be slightly higher", `bc.ts:279`), `maxRequestsPerMinute` | Same (`PY:_types.py:45`; `bc.py:292-294`) |
| Typed datasets; export formats | Compile-time generic only; label `userData` schemas (`bc.ts:1165-1188`). JSON, CSV (`JS:core/src/storages/dataset.ts:355-385`) | No schema found. JSON, CSV (`PY:storages/_dataset.py:343`) |
| Delivery to external stores (pipelines, sinks); delivery guarantees | **no** sinks; a `StorageClient` interface. Guarantee: **not found** | Storage clients for SQL and Redis. Guarantee: **not found**; at least once by code |
| Hooks, middlewares, plugins; how they are isolated | Hooks, `use()`, browser-pool hooks; **not isolated** | Pipeline middlewares, hooks; **not isolated** |
| Distributed or partitioned crawl | **partial**: several processes on one locked queue; results sent to the parent by hand (`parallel-scraping.mdx`) | **partial**: SQL and Redis clients; the default client is single-process |
| Scheduling of recurring crawls | **not found** | **not found** |
| Usage or spend limits | `maxRequestsPerCrawl` only | `max_requests_per_crawl` only |
| Response cache; WARC or HAR recording; replay in tests | **not found** | **no**: "does not offer any out-of-the-box functionality to create WARC files" (`PYdocs:04_guides/10_creating_web_archive.mdx`) |
| SSRF or egress protection | **not found** beyond http/https checks (`msrq.ts:21`) | **no**, stated (`11_secure_scraping.mdx`); schemes checked |
| Layered settings; operator lock | Defaults, environment variables, a `Configuration` object, crawler options (`configuration.ts:255-299`). Lock: **not found** | Same, through pydantic-settings. Lock: **not found** |
| Metrics, tracing, run report | Final statistics, retry histogram, error groups (`bc.ts:1055-1073`). Tracing: **not found** | Statistics; OpenTelemetry traces (`PY:otel/crawler_instrumentor.py`) |
| SDK languages; CLI; MCP server | JavaScript and TypeScript; `crawlee create`, `run`, `install-playwright-browsers` (`JS:cli/src/commands/`). MCP: **not found** | Python; `crawlee create` (`PY:_cli.py:132`). MCP: **not found** |
| Memory per in-flight page and per known URL | **not found** as a figure; structures in row 3; the 4 GB claim of A5 | **not found** |

---

## E. Against Goodfetch, structure only

| Aspect | Crawlee | Goodfetch (reported) | What the difference favours |
|---|---|---|---|
| Where the handler runs | In the crawler's process, as a function on its loop (`bc.ts:1679`; `bc.py:1676`) | In the program's process, asked over the Connection under a Lease; the engine is another process (D Q6.5; U §1). A code-free crawl's handler runs inside the engine (H step 26) | Speed per page favours Crawlee, with no protocol hop; capability favours Goodfetch, where one engine serves three SDK languages and its work does not share the handler's thread |
| Hand-offs per HTTP page | None between tasks or threads in JS; a worker task and thread hops for files and parse in Python (A3, B3) | Three round trips to the Politeness actor, two writer jobs and two blocking-pool hops in the raw cell (H §4) | Fewer hand-offs favour Crawlee's speed per page; use of several cores favours Goodfetch for the fetch and the analysis, which are independent tasks, though H §9 reports them chained behind three single owners; Crawlee JS parses on its one thread |
| What bounds work in flight | One number moved by host signals every 10 s (C2) | Four checks before a spawn: handler concurrency, governor admissions, the per-domain gate with its Permit, Limits (D Q1) | Adapting to the host with no setting favours Crawlee; protecting each site favours Goodfetch |
| Frontier and seen set | A hash-keyed Map checked in the handler's process at enqueue, plus client caches (`rp.ts:349-366`) | Rows of the run file; the duplicate check and the learned rules run in the writer's job at the outcome's commit, nine to ten statements per new link (H step 31, §6) | Speed of a duplicate check favours Crawlee; memory that does not grow with URLs, and equivalence rules, favour Goodfetch |
| Durable state | A JSON file per request, written four times (JS) or twice plus its queue's metadata file (Python), unsynced | One SQLite file per Run, one writer actor, jobs grouped per commit, an fsync at `full` (H §6) | Safety and write grouping favour Goodfetch; inspecting state with a text editor favours Crawlee |
| Outputs and the outcome | JS writes during the handler; Python stages, then commits in several writes (B3) | Records, links and the outcome commit in one writer job in a savepoint (H step 31; U §4) | Exactly-once outputs favour Goodfetch; Python sits between the two |
| Politeness | An optional delay kept in memory; throttling for listed domains in Python | A Permit per request through an actor that runs SQLite transactions, shared per user by default; robots.txt on by default (H §2, steps 2-3, 15, 33) | Speed favours Crawlee, which does no such work; safety toward sites and sharing across Runs favour Goodfetch |
| Request claim | A timestamp lock on batches of 25 (JS); an in-memory set (Python file system) | A Lease per attempt with an epoch, checked before each CDP command (H step 9; B §10) | Fencing of late writes favours Goodfetch; fewer writes per claim favours Crawlee's batch |
| Sessions and browsers | A Session is a cookie jar and score; one per browser in JS; one context per browser; up to 20 pages a browser; a page per request | A pool Session is a browser context with its own egress relay and seat actor; 8 contexts a process; a page per request (S Q4; B §11c) | Isolation between Sessions favours Goodfetch; work per Session opened favours Crawlee. Both draw a new Session until the pool is full (1,000 against 100) and both end a browser's use at 100 pages |
| Work per browser page | `newPage`, `goto`, `close` through Playwright; no interception unless asked (`playwright-utils.ts:208-240`) | 37 CDP commands and about 20 tasks a page, with interception, Filter lists, live hiding and the Consent runner on (B §4-5) | Engine work per page favours Crawlee as far as its own code shows; control of every request of the page favours Goodfetch. Playwright's own commands are not counted here |
| Choosing HTTP or browser | Per request, by a model of URL similarity; a sampled share runs both and compares pushed items; state in a key-value record | Per Label and domain key, by sample comparison of staged results, kept in the run file; five Fetch tiers decided, `http` and `browser` reported built (D §2; H §2; U §3) | Both compare what two runs of the same handler produced. The finer key and the persistence with the Run favour Goodfetch for capability; neither is favoured for speed from the code alone |
| The central type | `BasicCrawler`, 1,676 lines (JS), 58 methods (Python), extended by inheritance or a pipeline | `delivery.rs`, 2,051 lines and 56 functions behind two entry functions, with `attempt.rs`, 1,614 (D §2, Q7) | Neither: each has one large owner of the unit's path. Python's pipeline splits the steps the others keep in one type |
| Egress | No address check (section D) | The egress policy judged two to three times per page, and a relay per Session (H steps 12, 16; B §8) | Safety favours Goodfetch; speed favours Crawlee |

---

## Not verified

- Nothing was run: the N²/50 walk of the JS local queue, the four writes per request and the dropped unparsable file are read from code, not reproduced.
- Outside the repositories, so not read: `@apify/utilities` (`normalizeUrl`), `got-scraping` and `impit` (what they impersonate at the TLS layer), `proper-lockfile`, `@apify/timeout`, `fingerprint-generator` and `fingerprint-injector`, Playwright's commands per page, Apify's hosted storage client and platform (scheduling, hosted queues).
- `RequestQueueV1`, `RequestList`, `KeyValueStore`, `Statistics`, `ErrorSnapshotter`, the Puppeteer, JSDOM, LinkeDOM and Stagehand crawlers: outlined, not read in full. `JS:core/src/storages/dataset.ts` and the memory Dataset client: read for their interface only.
- Python: `MemoryStorageClient`, the Redis client's Lua scripts, the SQL client beyond its claim query and key, `HttpxHttpClient` and `CurlImpersonateHttpClient` beyond their outlines, the adaptive crawler and the `PydanticAiCrawler` beyond their headers, `ThrottlingRequestManager` beyond its header, its fetch order and its delay methods.
- Whether Python's shared browser context mixes cookies of different Sessions in practice (read at `_playwright_crawler.py:373-375`, not run).
- The method and field counts of `BasicCrawler` are pattern counts by `grep`, within a few of exact.
- Goodfetch's side is the review's own reports (H, B, D, S, U); I opened none of Goodfetch's code.
