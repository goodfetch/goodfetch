# Competitors: Firecrawl (self-hosted) and fastCRW

Read 2026-11-10 from the clones under `/mnt/HC_Volume_107255002/review-clones/`. Nothing was built or run; every count is read from code, none is measured. **LSP:** `documentSymbol` answered on the Rust clone (`crw-crawl/src/lib.rs`: its nine modules) and answered "No LSP server available for file type: .ts" on Firecrawl; all reading is `rg` and Read. **Disclosure:** beside the commands the brief lists, I printed ranges of clone files with `sed -n`, `cat`, `awk` and `head`, counted lines with `find … | xargs wc -l`, and ran read-only `git describe` and `git tag --points-at`; I read one image of the Firecrawl clone (`img/open-source-cloud.png`). No code of a clone was executed.

**Citations.** `FC:` = `firecrawl/firecrawl@v2.11.0:`, and inside it `api/` = `apps/api/src/`. Short names: `sw.ts` = `api/services/worker/scrape-worker.ts`; `nuq.ts`, `runner.ts` = `api/services/worker/nuq.ts`, `nuq-worker-runner.ts`; `cr.ts` = `api/lib/crawl-redis.ts`; `qj.ts` = `api/services/queue-jobs.ts`; `cl.ts` = `api/lib/concurrency-limit.ts`; `su.ts` = `api/scraper/scrapeURL/index.ts`; `eng.ts` = `api/scraper/scrapeURL/engines/index.ts`; `tf.ts` = `api/scraper/scrapeURL/transformers/index.ts`; `t2.ts` = `api/controllers/v2/types.ts`; `nuq.sql` = `apps/nuq-postgres/nuq.sql`; `pw.ts` = `apps/playwright-service-ts/api.ts`. `CRW:` = `fastcrw/crw@v0.43.1:`, with `crawl.rs` = `crates/crw-crawl/src/crawl.rs`; `state.rs` = `crates/crw-server/src/state.rs`; `rl.rs`, `hl.rs`, `http.rs` = `crates/crw-renderer/src/lib.rs`, `host_limiter.rs`, `http_only.rs`; `cfg.rs` = `crates/crw-core/src/config.rs`. Goodfetch's side is cited as reports, not verified by me: **H** `traces/http-tier-page.md`, **D** `code/crawl-delivery.md`, **X** `code/extraction.md`, **U** `understanding.md`.

Claims are marked **[code]**, **[docs]** or **[claim]**.

---

## A. Firecrawl

### A1. Identity

- `firecrawl/firecrawl`, tag `v2.11.0` (the same commit also carries `v2.10.30`), commit `ef12eb36b2f3`, dated 2026-06-18. Manifest version `1.0.0` (`FC:apps/api/package.json`). AGPL-3.0; the SDKs MIT (`FC:README.md:751`).
- TypeScript on Node, with a Rust N-API module, a Go HTML-to-Markdown library and a Playwright service. `apps/api/src`: 118,611 lines of `.ts` outside tests (162,391 with them); `apps/api/native/src`: 6,338 lines of Rust; `pw.ts`: 481 lines.
- Its sentence: "Convert any URL to markdown, HTML, screenshots, or structured JSON" behind Search, Scrape, Crawl, Map (`FC:README.md:65-82`).

### A2. How it is built

**Processes [code].** One `api` container starts, through a harness, about ten Node processes: the Express API, a `worker` (BullMQ queues and the crawl-finished consumer), an `extract-worker`, `NUQ_WORKER_COUNT` scrape workers (default 5, `FC:api/config.ts:189`), a prefetch worker and a reconciler (`FC:api/harness.ts:830-908`). Beside it run PostgreSQL with `pg_cron` (the queue), Redis, RabbitMQ and the Playwright service (`FC:docker-compose.yaml:63-172`).

**Main types [code].**
- `NuQ` (`nuq.ts:94`): a job queue that is one PostgreSQL table per queue, `nuq.queue_scrape` with `status`, `priority`, `lock`, `locked_at`, `stalls`, `data jsonb`, `returnvalue jsonb`, `owner_id` (team), `group_id` (crawl) (`nuq.sql:48-64`). A sibling `_backlog` table holds jobs over a concurrency limit (`:102-112`). `nuq.group_crawl` is one row per crawl (`:249-257`).
- `StoredCrawl` (`cr.ts:12-34`): the crawl's options and its robots.txt text as one JSON value in Redis, 24-hour expiry (`:54-59`). Around it, Redis sets per crawl: `visited`, `visited_unique`, `jobs`, `jobs_done`, a sorted set of done jobs (`:114-188`, `:449-498`).
- `WebCrawler` (`FC:api/scraper/WebScraper/crawler.ts:48`): scope filters and robots.txt. It is rebuilt from the `StoredCrawl` in every job (`cr.ts:560-609`), so robots.txt is parsed again per page.
- `Meta` (`su.ts:113`) and the `Engine` table (`eng.ts:34-48, :210-514`): each engine declares which feature flags it supports and a `quality` number.
- The transformer stack (`tf.ts:580-603`): 20 functions run in order over one `Document`, 22 when the hosted index is set; its own comment: "TODO: allow some of these to run in parallel" (`:579`).
- Redis has five jobs: the crawl state above; the per-team and per-crawl concurrency sets and backlog (`cl.ts:24-31`); the per-team semaphore; the API rate limiter; and BullMQ queues for billing, deep research and llms.txt (`FC:api/services/queue-service.ts:27-30`).

**Concurrency [code].** A scrape worker is a loop that takes one job, awaits it, writes its end, and takes the next (`runner.ts:111-191`): one page in flight per process. Throughput scales by adding processes or machines against the shared table (`FOR UPDATE SKIP LOCKED`, `nuq.ts:1255, :1324`). With RabbitMQ set, a prefetch worker claims up to 500 queued rows every 250 ms and publishes each job's whole JSON to a quorum queue (`nuq.ts:1249-1269`; `FC:api/services/worker/nuq-prefetch-worker.ts:54-62`); workers `get` from it with `noAck` (`nuq.ts:1296-1299`). The Playwright service bounds its pages with an in-process semaphore, 10 by default (`pw.ts:17, :156`).

**State and crashes [code].** Pending work is rows; a claimed row carries `lock` and `locked_at`, renewed every 15 s (`runner.ts:133-146`). A `pg_cron` job every 15 s returns rows locked for over a minute to `queued` and counts a stall; at 9 stalls the job fails (`nuq.sql:131-135`). So a killed worker's page is scraped again: at-least-once. Crawl completion is another `pg_cron` job that finds groups with no queued, active or backlogged job (`:270-290`). Self-hosted, a page's result is the row's `returnvalue` ("only for selfhost", `:59`; `sw.ts:1378-1384`), deleted with the crawl after its time to live, 24 hours by default (`nuq.sql:301-325`; `FC:api/controllers/v2/crawl.ts:224-228`).

**Extension [code].** None for a user's code: no hook, middleware or plugin. Capabilities are environment variables (`FC:api/config.ts`), and several are URLs of services the repository does not hold (A4).

### A3. One unit end to end

**One `/v2/scrape` [code].** It never enters the queue.
1. Express route, auth, zod validation (`FC:api/controllers/v2/scrape.ts:64`).
2. A per-team semaphore: a Redis Lua script polled with 25 to 250 ms backoff, a 30 s lease with a heartbeat (`FC:api/services/worker/team-semaphore.ts:73-128, :35, :312`). Self-hosted it is bypassed (`:289-296`).
3. `processJobInternal(job)` runs in the API process, `skipNuq: true` (`scrape.ts:288, :302`) → `processJob` (`sw.ts:216`) → `scrapeURL` (`su.ts:1052`).
4. `buildFallbackList` sorts the engines by supported feature score, then `quality` (`eng.ts:543-710`). Self-hosted, with the Playwright service's URL set as the compose file does, the list is `playwright` (20), then `fetch` (5) (`:65-83, :346-366, :409-429`).
5. The waterfall (`su.ts:725-924`): start the first engine; if it has not answered within its "max reasonable time" (30 s plus `waitFor` for Playwright, `FC:api/scraper/scrapeURL/engines/playwright/index.ts:50-52`), start the next and race them. **Process hop:** an HTTP `POST` to the Playwright service, which opens a new browser context and page per request, waits for `load`, returns `page.content()` and closes both (`pw.ts:411-465`).
6. A result counts as a success when its Markdown is non-empty or its status is not 2xx (`su.ts:586-628`). To judge that, the loop cleans the HTML and converts it to Markdown once (`:565-583`); the transformers then do both again (`tf.ts:64, :142`).
7. Transformers: clean HTML (Rust `transformHtml`, kuchikiki), Markdown (the Go library through `koffi`, or an HTTP service, or `turndown`; `FC:api/lib/html-to-markdown.ts:71-152`), links, images, metadata, then the model steps (`performLLMExtract`, summary, query) and the diff. Each native call receives the HTML as a string and parses it again (`FC:apps/api/native/src/html.rs:41, :70, :146, :417, :691, :757`).
8. The JSON response. No durable write self-hosted (`FC:api/services/logging/log_job.ts:72-74`).

**One page of a `/v2/crawl` [code].**
1. `POST /v2/crawl`: fetch robots.txt, insert the group row, save the `StoredCrawl`, insert one `kickoff` job (**durable**, `crawl.ts:212-257`).
2. The kickoff job locks the seed URL, inserts its scrape job, and inserts one job per candidate sitemap, 20 at most (`sw.ts:989-1085, :932-940`).
3. Prefetch worker: `UPDATE … SET status='active'` (**durable**), publish to RabbitMQ (**process hop**).
4. A scrape worker `get`s the job, arms the lock renewal, reads the `StoredCrawl` (Redis), and runs the pipeline of the scrape above, up to 3 times while the status is not 2xx (`FC:api/main/runWebScraper.ts:61-121`). `rawHtml` is added to the formats for the link pass (`:20-26`).
5. Links: the Rust `extractLinks` parses the raw HTML; `filterLinks` applies scope, depth and the crawl's one robots.txt (`sw.ts:440-447`; `FC:apps/api/native/src/crawler.rs:233-246, :342`).
6. Per kept link, awaited one after another (`sw.ts:459-509`): `lockURL` (`SCARD` for the limit, `SADD` to `visited`, `SADD` to `visited_unique`; `cr.ts:463-493`), a priority read, the options re-validated by zod (`sw.ts:481`), a `ZADD`, the `StoredCrawl` read again (`qj.ts:205-206`), one `INSERT` of the child job with the crawl's whole scrape options (**durable**, `nuq.ts:827`), and `addCrawlJob`. By my count that is eight Redis round trips and one PostgreSQL insert per new link.
7. `addCrawlJobDone` (Redis), a webhook event, then `jobFinish`: `UPDATE … SET status='completed', returnvalue=$3` (**durable**, `nuq.ts:1379`).
8. `GET /v2/crawl/:id` reads counts and done rows from PostgreSQL, 10 MiB of documents per page of results (`FC:api/controllers/v2/crawl-status.ts:281-298`).

### A4. What makes it capable, and its weak points

**Structure that explains the capability [code].**
- **The queue is a database table.** Any number of stateless workers on any number of machines pull from it; status, pagination of results and cancellation are queries. This is the one structural choice that gives distributed crawling.
- **Engines as a declared table.** A feature flag (actions, screenshot, PDF, stealth proxy, location) selects engines by score; a failure can add or remove a flag and rerun the loop (`su.ts:1192-1266`), within a retry budget (6 attempts, `FC:api/config.ts:171`).
- **Racing instead of waiting:** a slow engine is not cancelled when the next one starts (`su.ts:770-803`).
- **Tenancy in the data model:** every job has an owner; concurrency, backlog, priority and billing hang on it (`qj.ts:348-498`; `cl.ts:291-399`).
- **A wide format list** computed by one transformer stack: Markdown, HTML, raw HTML, links, images, screenshot, summary, JSON by a model, deterministic JSON, change tracking, branding, product, attributes, question, highlights, audio, video (`t2.ts:341-471, :622-639`).

**What the open repository lacks.** `SELF_HOST.md` says: no access to Fire-engine, "which includes advanced features for handling IP blocks, robot detection mechanisms, and more" (`FC:SELF_HOST.md:23`); methods beyond "basic fetch and Playwright" need manual configuration (`:24`); Supabase cannot be configured, so database authentication and logging are off (`:173, :183`) **[docs]**. The README's picture puts in the cloud only: bypassing bot protections, proxy rotation, the dashboard, actions, "browserless + browserful scraping" and enterprise features **[docs]**. The code agrees: the six `fire-engine` engines call `FIRE_ENGINE_BETA_URL` (`FC:api/scraper/scrapeURL/engines/fire-engine/scrape.ts:176-177`); actions fail without them (`su.ts:687-696`); the open engines support neither screenshot, location, mobile nor stealth proxy (`eng.ts:346-366, :409-429`); change tracking reads a database function and a storage bucket (`FC:api/scraper/scrapeURL/transformers/diff.ts:94-126`); the index cache needs `INDEX_DATABASE_URL` (`FC:api/services/index.ts:182-183`); `/agent` and `/browser` need `EXTRACT_V3_BETA_URL` and `BROWSER_SERVICE_URL` (`FC:api/controllers/v2/agent.ts:49`; `browser.ts:217-221`) **[code]**.

**Weak points its own code shows [code].**
- **No politeness per domain.** Limits are per team and per crawl (`maxConcurrency`, `delay`); nothing is keyed by host. Self-hosted, the team limits are bypassed (`qj.ts:372-373`). robots.txt's Crawl-delay is parsed and its use is commented out (`crawl.ts:213-216`). No backoff on 429 or `Retry-After`: a crawl page that is not 2xx is scraped again at once, up to 3 times, and under `proxy: auto` a 401, 403 or 429 adds the stealth-proxy flag (`su.ts:592-612`).
- **The duplicate check and the enqueue are separate writes in two stores.** A worker that dies between `lockURL` and the child's `INSERT` leaves the URL in `visited` with no job; I found nothing that enqueues it later. The limit check (`SCARD`) and the add are not atomic either (`cr.ts:463-476`).
- **Work per page that depends only on the crawl:** the `StoredCrawl` read and parsed several times, robots.txt re-parsed, options re-validated per link.
- **The page is parsed many times** and converted to Markdown twice (A3 steps 6 and 7).
- **Self-hosted, every page goes to the browser first**: the choice is by declared quality, not by what the page needs.
- **One robots.txt per crawl**, the seed origin's, applied to every link whatever its host.
- **Large units:** `processJob` runs from `sw.ts:216` to `:894`; `t2.ts` is 2,320 lines; `su.ts` 1,460.
- **Settings the code does not read:** `docker-compose.yaml` passes `NUM_WORKERS_PER_QUEUE`, `MAX_CONCURRENT_JOBS` and `BROWSER_POOL_SIZE` (`:34-37`); `rg` finds none of them under `apps/api/src`.
- **Maintenance the queue needs:** 25 scheduled `REINDEX` jobs and a watchdog over them (`nuq.sql:151-182, :238-247`); an experimental FoundationDB backend sits beside it (`FC:docker-compose.yaml:174-207`).

### A5. Its own performance claims

- "Covers 96% of the web" and "P95 latency of 3.4s across millions of pages" (`FC:README.md:54-55`) **[claim]**: no method in the repository; the link is to a blog. The README does not say for which deployment.
- `nuq.sql` comments give production figures: an 18M-row queue table, about 86 deleted rows a second, about 19,000 crawl groups arriving an hour (`:79, :292-300`) **[claim]**.

---

## B. fastCRW

### B1. Identity

- `fastcrw/crw`, tag `v0.43.1`, commit `ec4847fa14d3`, dated 2026-11-09. Workspace version `0.43.1` (`CRW:Cargo.toml:19`), Rust 2024, AGPL-3.0; SDKs MIT (`CRW:README.md:220`).
- 11 crates, 133,773 lines of Rust under `crates/*/src`, unit tests included (in `rl.rs`, 5,039 of 11,595 lines precede the tests).
- Its sentence: "a single Rust binary that scrapes, crawls, maps, searches and extracts web content, plus a managed SaaS built on top of it" (`CRW:AGENTS.md:9-10`).

### B2. How it is built

**Processes [code].** One Tokio process: `crw-server` (Axum), or `crw` embedding the same library; four binaries in all (`CRW:AGENTS.md:32-35`). JavaScript rendering needs a browser outside it: LightPanda or Chrome over a CDP WebSocket, as compose services or a child process the binary spawns (`CRW:docker-compose.yml:134, :184`; `CRW:crates/crw-renderer/src/browser.rs:1-8`). Search needs SearXNG (`:88`).

**Main types [code].**
- `AppState` (`state.rs:277-300`): the config, one `FallbackRenderer`, `crawl_jobs: Arc<RwLock<HashMap<Uuid, CrawlJob>>>`, a semaphore of 10 crawl jobs (`:115`).
- `CrawlJob` (`:89-97`): a `watch` channel of `CrawlState` and an abort handle. `CrawlState` carries the counts and, at the end, every page.
- `FallbackRenderer` (`rl.rs:897-1031`): the HTTP fetcher, the JS renderers behind the `PageFetcher` trait (`CRW:crates/crw-renderer/src/traits.rs:8-31`), per-host preferences, circuit breakers per host and renderer, proxy rotator, semaphores for hedges and recovery arms.
- Process-wide statics: the per-host limiter map (`hl.rs:28-29`), the extraction semaphore (`CRW:crates/crw-crawl/src/extract_pool.rs:25`), the page cache.

**Concurrency [code].** Tokio; one spawned task per crawl job (`state.rs:499`). The one wide fan-out is batch scrape: `for_each_concurrent(max_concurrency, …)` polls its URLs inside the job's single task, 10 by default, under an optional process-wide cap (`state.rs:285-292, :660-675`). Request-scoped values (proxy, country, traffic class) travel in task-locals (`rl.rs:88-162`). Extraction runs on `spawn_blocking` under a `ReservedSemaphore` sized at two thirds of the cores, with a share kept for interactive requests (`extract_pool.rs:30-35, :70-79`; `CRW:crates/crw-core/src/reserved_sem.rs:1-14`).

**State and crashes [code].** Everything is in memory. A restart loses every job, its frontier and its results. Finished jobs are evicted after `job_ttl_secs`, 3,600 (`state.rs:421-449`; `CRW:config.default.toml:96`).

**Extension [code].** Cargo features choose what a build contains: `cdp`, `impersonated`, `camoufox`, `cloak`, all off by default; the Docker build turns on `cdp,impersonated` (`CRW:crates/crw-renderer/Cargo.toml` `[features]`; `CRW:Dockerfile:30`). Then a layered TOML config with `CRW_…` environment overrides. No hooks or plugins.

### B3. One unit end to end (one crawled page)

All in the job's one task unless said [code].
1. `POST /v1/crawl` validates the URL against the SSRF rules, inserts the `CrawlJob`, spawns the task, answers the ID (`CRW:crates/crw-server/src/routes/crawl.rs:38-59`; `state.rs:456-554`).
2. The task takes a crawl-job permit, fetches robots.txt (15 s limit, fails open; `crawl.rs:299-336`), and owns `visited: HashSet<String>`, `queue: VecDeque<(String, u32)>`, `results: Vec<ScrapeData>` (`:346-348`).
3. `queue.pop_front()`; robots check on path and query (`:357-372`); a permit of a per-crawl semaphore (`:374`). The body then awaits the fetch in place: **the loop handles one page at a time** (`state.rs:288` says "crawl is BFS-sequential").
4. `renderer.fetch` (`crawl.rs:400-411`) → `fetch_inner` (`rl.rs:2138`): the per-registrable-domain limiter, a `DashMap` entry holding a rate limiter and a semaphore (`hl.rs:98-110`); default one request in flight and 10 a second per domain (`cfg.rs:1727-1728`; `config.default.toml:91`).
5. HTTP tier: `reqwest`, body read through a size cap (`http.rs:1146`), decoded by charset (`:1234-1244`); one retry on 502 to 504 or a read timeout (`:39, :146-148`); a 429 is retried once through a fallback proxy if one is set (`:154-156, :214-216`).
6. Detectors read the body: needs JavaScript, thin, bot wall, Cloudflare challenge, hard-block status. If any fires: the impersonated HTTP hop, then `fetch_with_js`, a ladder of LightPanda, Chrome, Chrome through a proxy, with breakers and a learned per-host preference (`rl.rs:2793-2978, :3402`; `CRW:crates/crw-renderer/AGENTS.md`). **Process hop** to the browser over the WebSocket.
7. Links: `extract_links` over the HTML; same origin, not a static asset; `visited.insert` and `queue.push_back` while `visited.len() < max_pages` (`crawl.rs:107-151`).
8. **Thread hop:** `extract_offloaded` → `crw_extract::extract` on a blocking thread (`crawl.rs:542-568`): clean (lol_html), CSS or XPath selection, readability, Markdown (htmd), with several candidate conversions scored and the best kept (`CRW:crates/crw-extract/src/lib.rs:400-1069`).
9. Block classification; optionally a model call for `jsonSchema` (`crawl.rs:610-677`).
10. `results.push(data)`; a progress value without data on the `watch` (`:679-692`). At the end one `Completed` value carries all pages (`:695-704`). **No durable write anywhere.**

### B4. What makes it fast or capable, and its weak points

**Structure that explains the speed [code].**
- **Nothing between a request and its fetch but in-process calls:** no queue, no store, no second process for HTTP pages. The frontier is two standard collections owned by one task.
- **HTTP first, browser by evidence:** a page is rendered only when detectors over its body say so, and a host that keeps failing LightPanda is promoted to Chrome for later pages (`CRW:crates/crw-renderer/src/preference.rs:1-12`).
- **CPU work off the reactor under a bound**, with a reserved lane so batch work cannot starve a single scrape.
- **Politeness in memory, per registrable domain, process-wide:** one `DashMap` lookup and a semaphore; shared by scrape, batch and crawl.
- **A fetch cache** (moka, 256 MB, `maxAge` per reader) shares one fetch between extractions (`CRW:crates/crw-crawl/src/page_cache.rs:1-37`).

**Structure that explains the capability [code].** The renderer's policy modules (detector, breaker, preference, egress latch) are separate from the ladder that reads them; a Firecrawl-compatible API is mounted beside the native one and held by contract tests (`CRW:AGENTS.md:41-43, :117-118`); the browser pool keeps long-lived CDP connections and gives each request a fresh browser context (`CRW:crates/crw-renderer/src/browser_pool.rs:1-13`).

**Weak points its own code shows [code].**
- **A crawl is serial and small:** one page at a time, at most 1,000 pages and depth 10 (`crawl.rs:230-231`), at most 10 jobs a process. `visited` is capped at `max_pages`, so URLs refused later by robots.txt or failing still used a place.
- **Nothing survives a restart**, and results are one growing `Vec` returned whole: each status read after the end clones every page (`routes/crawl.rs:106`).
- **A crawl never reads sitemaps** (only `/map` does, `crawl.rs:708-761`), and it stays on the seed's origin.
- **Crawl-delay is not read:** the robots parser keeps `Allow`, `Disallow` and `Sitemap` (`CRW:crates/crw-crawl/src/robots.rs:80-140`); `per_host_min_interval_ms` is documented as its floor and has no reader (`cfg.rs:1718-1723`).
- **Very large functions:** `fetch_with_js` is 1,515 lines (`rl.rs:3402-4916`), `scrape_url_inner` about 1,230 (`CRW:crates/crw-crawl/src/single.rs:159-1390`), `fetch_inner` about 920, each under `#[allow(clippy::too_many_arguments)]`.
- **Options the loop ignores:** `run_crawl_inner` discards `requests_per_second`, `per_host_max_concurrent` and `jitter_factor` (`crawl.rs:222, :345`); the per-crawl semaphore of `max_concurrency` never has a second holder.
- **A blocking parse cannot be cancelled:** a timeout frees the caller, not the permit (`extract_pool.rs:64-69`, the file's own note).
- **Globals:** limiter, extraction semaphore and cache are process statics, first configuration wins (`hl.rs:10-13`).

### B5. Its own performance claims

All **[claim]**, from `CRW:BENCHMARKS.md` and `CRW:README.md:80-94`:
- On Firecrawl's public 1,000-URL dataset, run 2026-05-08 with `bench/diagnose_3way.py`, concurrency 5, timeout 120 s: truth-recall 63.74 % for fastCRW, 59.95 % for Crawl4AI, 56.04 % for Firecrawl (522 of 819 labeled URLs); p50 latency 1,914, 1,916 and 2,305 ms; 0 thrown errors in 3,000 requests (`BENCHMARKS.md:3-17`). The competitors ran locally in the author's containers (`:44-59`). The machine is not stated.
- Idle memory "~14 MB", by `docker top … -eo rss` 15 s after start, on v0.30.0 (`:36-38`); download "~10 MB" (`:29`). The others' memory is given as "Large", unmeasured (`:30`).
- "90.0%" of 600 AA-Omniscience questions (`README.md:93-94`); the method is on its website: not in the repository.

These are scrape figures. The repository states no crawl throughput.

---

## C. The brief's questions

1. **Firecrawl's `/scrape` and `/crawl` end to end:** A3. **A worker crash loses** the page's work in progress; the row is requeued after a minute, up to 9 times; children locked in Redis but not yet inserted are lost (A4). A crash of the API process loses a synchronous scrape outright. **Concurrency per team:** a Redis semaphore for synchronous scrapes; for queued jobs a sorted set of active job IDs per team, a backlog table and sorted set when full, a queue limit of 2,000 per unit of concurrency between 50,000 and 2,000,000 (`FC:api/lib/concurrency-redis.ts:8-10`), and promotion of the next job when one ends (`cl.ts:291-399`). All bypassed self-hosted.
2. **Firecrawl's surface:** routes for scrape, batch scrape, crawl, map, search, extract, parse, agent, browser and interact, monitor (`FC:api/routes/v2.ts`); formats and nine action types (`t2.ts:257-307`); change tracking as a format; search through Fire-engine, else SearXNG, else DuckDuckGo's HTML page (`FC:api/search/v2/index.ts:42-77`); model calls through the AI SDK with OpenAI or Ollama by default (`FC:api/lib/generic-ai.ts:22-38`); SDKs in nine languages under `apps/`; the CLI and the MCP server live in other repositories (`FC:firecrawl-cli/README.md`; `FC:README.md:310`).
3. **fastCRW:** one binary and optional browser and search services; it crawls breadth-first, serially, in one task; it stores nothing (B2, B3).

---

## D. Feature checklist

| Feature | Firecrawl, self-hosted | fastCRW |
|---|---|---|
| Resume after a clean stop | partial: pending rows stay queued and workers go on at restart; no "resume a crawl" call (`runner.ts:102-111`) | no: state in memory (`state.rs:280`) |
| Resume after a kill, each page once | partial: at-least-once; a killed job runs again (`nuq.sql:131-135`); a child can be lost (A4) | no |
| Frontier and seen set; bound | PostgreSQL rows and Redis sets; `limit` (default 10,000, `t2.ts:1089`), 24 h expiry, backlog limit | `VecDeque` and `HashSet` in the task; ≤ 1,000 URLs (`crawl.rs:141, :231`) |
| Exact duplicate check | yes: `SADD` (`cr.ts:473-486`) | yes: `HashSet` (`crawl.rs:141`) |
| Normalization; equivalence; traps | fixed: fragment, optional query drop (`cr.ts:344-358`); `deduplicateSimilarURLs` folds www, scheme, `index.html`, trailing slash (`:373-447`); no learned rules; traps: depth limits only | scheme and host case, fragment, trailing slash (`CRW:crates/crw-crawl/src/url_filter.rs:207-235`); tracking and action parameters for `/map` only (`state.rs:348-374`); traps: not found |
| robots.txt by default; Crawl-delay | yes on crawl links (`t2.ts:1093`); on `/scrape` only by a team flag (`FC:api/scraper/scrapeURL/shouldCheckRobots.ts:7-15`); Crawl-delay parsed, unused | yes on crawl and map (`config.default.toml:92`); Crawl-delay no |
| Per-domain concurrency and delay | no: per crawl (`maxConcurrency`; `delay` ≤ 60 s makes it 1, `cl.ts:245-251`), none by default | yes: 1 in flight and 10 a second per registrable domain |
| Politeness shared across processes | no (team limits are, in Redis) | no: one process |
| Backoff on 429, Retry-After | no; 401, 403, 429 add the stealth-proxy flag | partial: 429 retried once through another egress; breakers per host; no Retry-After |
| Fair scheduling across domains | no: priority and creation time; priority grows with a team's load (`FC:api/lib/job-priority.ts:57-67`) | no: one FIFO per job |
| Retries; what repeats | up to 3 scrapes while not 2xx; the engine loop; 9 stalls. A stalled job repeats the whole page | one HTTP retry, then tier escalation; a failed page is recorded, not retried |
| HTTP and browser in one crawl; automatic choice | yes; by engine quality, browser first | yes; by detectors on the HTTP body, HTTP first |
| Headless browsers | Chromium through Playwright, one context per request (`pw.ts:185-198`) | LightPanda and Chrome over CDP; Camoufox by feature (`rl.rs:897-1031`) |
| TLS and HTTP impersonation | no in the repository (hosted `tlsclient` engine) | yes behind the `impersonated` feature (wreq) (`CRW:Cargo.toml:45-58`) |
| Stealth, challenges | no: a random user agent (`pw.ts:201`) | partial: stealth headers, Cloudflare detection and wait (`rl.rs:2041-2045`); a Turnstile-solver arm calls an external sidecar, by feature (`:993-1003`) |
| Proxy rotation, sessions | one `PROXY_SERVER` (`FC:api/scraper/scrapeURL/engines/utils/safeFetch.ts:23-34`); rotation hosted **[docs]** | list with `round_robin`, `random`, `sticky_per_host`, per request too (`cfg.rs:1705-1712`; `crawl.rs:236-246`); no session pool |
| Ad and tracker blocking; consent | 13 ad domains, optional media block (`pw.ts:158-172, :228-258`); consent: `.cookie` selectors removed from main content | resource blocking off by default (`cfg.rs:996-998`); a consent dismissal script (`CRW:crates/crw-renderer/src/cdp.rs:277-283`) |
| Main content; Markdown | yes: a fixed exclusion list of selectors (`FC:api/scraper/scrapeURL/lib/removeUnwantedElements.ts:9-51`); Markdown by the Go library | yes: readability with per-domain selector overrides and a scored fallback chain; htmd |
| Structured extraction | CSS: `includeTags`, `attributes` format; XPath not found; model: yes, several providers (`FC:api/lib/generic-ai.ts:22-38`) | CSS and XPath on scrape, not on crawl pages (`crawl.rs:556-557`); model: yes (`CRW:crates/crw-extract/src/llm.rs:1-2`) |
| Sitemaps; feeds; revisit | sitemaps yes; feeds not found; monitors need the product database | sitemaps for `/map` only; feeds no; revisit no ("SaaS-side", `crawl.rs:594-597`) |
| Scope, depth, limits | include and exclude regexes, discovery depth, limit, subdomains, external links (`t2.ts:1085-1107`) | depth ≤ 10, pages ≤ 1,000, same origin; no path filter among a crawl request's fields (`CRW:crates/crw-core/src/types.rs:1325-1367`) |
| Typed datasets; exports | no: JSON documents by API | no |
| Sinks; guarantees | webhooks, HMAC-signed (`FC:api/services/webhook/delivery.ts:166-168`); retry policy not read | no |
| Hooks, plugins | no | no |
| Distributed crawl | yes: workers share the queue | no |
| Recurring crawls | partial: `/monitor` and a scheduler in the repository, on the product database | no |
| Usage limits | credits, hosted; `limit` capped by credits (`crawl.ts:174-178`) | `credit_cost` fields; global rate limit (`config.default.toml:11`) |
| Cache; WARC or HAR; replay | index cache hosted only; a request mock for its own tests (`FC:api/scraper/scrapeURL/lib/mock.ts`) | in-memory fetch cache; no recording |
| SSRF protection | yes: peer address checked after connect (`safeFetch.ts:45-61`); every browser request checked with a DNS lookup (`pw.ts:61-113, :235-248`) | yes: resolved-address check, redirect policy, CDP interception (`CRW:crates/crw-core/src/url_safety.rs:6-124`) |
| Layered settings; lock | environment only | TOML layers and environment; no lock |
| Metrics, tracing, report | Prometheus per worker, OpenTelemetry spans, Sentry (`runner.ts:74-79`) | Prometheus `/metrics`; structured logs; no run report |
| SDKs; CLI; MCP | nine SDKs here; CLI and MCP elsewhere | Python and TypeScript; CLI; MCP built in |
| Memory per page, per URL | not stated; a pending URL is a row holding the crawl's options | not stated; `/map` bounds 5M URLs at "a few hundred MB" (`crawl.rs:21-24`) |

---

## E. Against Goodfetch, structure only

| Aspect | Firecrawl | fastCRW | Goodfetch (reported) | The difference favours |
|---|---|---|---|---|
| Process model | About ten Node processes and four services (A2) | One process; browsers outside | One engine process; inside it a Run's loop task, its attempt tasks and two actor threads; a program's handler runs in the Client's process (U §1; H §3; D Q6.5) | Firecrawl for adding machines; the other two for hops per page |
| A page's concurrency | One page per worker process | One page per crawl job | Up to 16 attempt tasks per Connection under four bounds (D Q1) | Goodfetch for pages in flight per process |
| Frontier | Rows and Redis sets, each row a full job | Two collections in a task | Rows of the run file; bounded per-domain queues in the loop (D Q6.1) | fastCRW for speed; Firecrawl and Goodfetch for size and survival |
| Duplicate check and enqueue | Redis, then PostgreSQL, no transaction | One `HashSet` insert | Inside the outcome's one writer transaction with the Records (H step 31) | Goodfetch for safety; fastCRW for speed |
| Durable writes per page | Two updates of the job row, one more per 15 s it runs; per new link one insert and eight Redis round trips | None | Two writer jobs in group commits, three or four Politeness transactions (H §4, §6) | fastCRW for speed; Goodfetch for one atomic outcome |
| After a kill | Page rescraped after a minute | All lost | A leased row is settled by a resume (D Q4; U §3) | Goodfetch and Firecrawl for capability |
| Politeness | Per team and crawl | In-memory, per registrable domain | A Permit per request in a SQLite file shared by a user's Runs (H steps 2-3) | fastCRW for speed; Goodfetch for sharing across processes |
| Tier choice | Declared quality; race on a timer | Evidence in the HTTP body; learned per host in memory | Learned per Label and domain by sample comparison, kept in the run file (D §2) | fastCRW for the fewest moving parts; Goodfetch for a choice checked against the browser's result |
| Parsing | A parse per native call; Markdown twice | Clean, select, several scored conversions, one blocking hop | One streaming pass or one tree for the first stage; formats parse again in a code-free crawl (X Q1) | Goodfetch for work per page; fastCRW for output robustness |
| Capability switches | Environment variables; hosted URLs | Cargo features, then config | Settings, never Cargo features (U §4) | Goodfetch for one binary serving every setting |
| A user's code | None | None | Labels and handlers; Hooks and Plugins promised, unbuilt (U §3) | Goodfetch for capability |
| Largest units | `processJob` 680 lines | `fetch_with_js` 1,515 lines; `rl.rs` 11,595 | `delivery.rs` 2,051 lines, 14 concerns, import rules checked (D §2, Q7) | none clearly |
| Model extraction | Formats in the scrape pipeline, shipping | `json` format, shipping | AI verbs promised, tickets open (U §3) | the competitors, today |
| Where results go | The job row's `returnvalue`, read by a paginated status call; webhooks | One in-memory array, returned whole | Records committed with their attempt into a Dataset; Exports built, Sinks open (U §3; H step 31) | Goodfetch for a typed, durable result; Firecrawl for delivery that ships today |
| Egress check | Fetch engine: after the connection opens, a private peer address destroys the socket (`safeFetch.ts:45-61`); browser: each request checked with the service's own DNS lookup | Before the request: resolved addresses for the seed, each redirect and each browser request (`CRW:crates/crw-core/src/url_safety.rs:6-15`; `CRW:crates/crw-renderer/src/cdp.rs:1164-1214`); a name check only for a crawl's discovered links (`crawl.rs:64-66, :119`) | Judged before each send, twice per URL, with an address check that resolves the name (H steps 12, 16) | fastCRW and Goodfetch for safety: the check comes before the connection |

---

## Not verified

- No figure was measured. Round-trip and statement counts are mine, read from code.
- Firecrawl: the FoundationDB backend (`nuq-fdb`), the reconciler workers, the webhook retry policy, `/extract`'s pipeline (`lib/extract`), `/map`'s ranking, the monitor scheduler, the v0 and v1 controllers beyond `/scrape`, whether the API rate limiter runs for the self-hosted bypass identity, and whether the Redis that holds `visited` may evict keys (its connection is named `redisEvictConnection`).
- Firecrawl hosted behaviour (Fire-engine, proxies, the index): not in the repository.
- That a child URL locked but not inserted is never enqueued again: I found no code that does it; I did not read every worker.
- fastCRW: `cdp.rs` (6,318 lines) and `browser_pool.rs` beyond their headers; `fetch_with_js` and `scrape_url_inner` beyond their outlines and decision points; the breaker's thresholds; `crw-browse`, `crw-search`, `crw-diff`; the batch and extract jobs beyond `state.rs:560-760`; whether the page cache serves crawl pages.
- fastCRW's benchmark harness (`bench/`) was not read; its figures are the repository's word.
- The Goodfetch column repeats the review's reports; I opened none of Goodfetch's code.
