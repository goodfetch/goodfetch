# Crawler per-page work and durability: claim check against primary sources

Checked 2026-10-31 with WebSearch and WebFetch only (Exa unused). Quotes are verbatim unless marked "paraphrase". "master"/"main" means the default branch on that date, so line numbers would drift; files and symbols are named instead. Two PDFs (Najork & Heydon SRC-173, IRLbot WWW 2008) were fetched with WebFetch and their text pulled out with a stdlib-only Python script, because the fetch model could not read compressed PDF streams.

Verdict key: CONFIRMED = the source says it. PARTLY = right in substance but wrong in a detail that matters, or version-dependent. WRONG = the source contradicts it.

---

## 1. Heritrix 3: CrawlURI through processor chains, checkpoints, BdbFrontier

**Verdict: CONFIRMED on chains and BDB JE. PARTLY on durability: between checkpoints there is no transactional durability, only an approximate replay journal.**

### Per-URI processing
- `ToeThread` (https://github.com/internetarchive/heritrix3/blob/master/engine/src/main/java/org/archive/crawler/framework/ToeThread.java). Javadoc: "One "worker thread"; asks for CrawlURIs, processes them, repeats unless told otherwise." The loop in `run()`:
  `CrawlURI curi = controller.getFrontier().next();` -> `controller.getFetchChain().process(curi,this);` -> `controller.getFrontier().beginDisposition(curi);` -> `controller.getDispositionChain().process(curi,this);` -> `controller.getFrontier().finished(currentCuri);`
- Default chains, from the stock profile (https://github.com/internetarchive/heritrix3/blob/master/engine/src/main/resources/org/archive/crawler/restlet/profile-crawler-beans.cxml):
  - `CandidateChain`: `candidateScoper`, `preparer`
  - `FetchChain`: `preselector`, `preconditions`, `fetchDns`, `fetchHttp`, `botBlockDetector`, `extractorHttp`, `extractorRobotsTxt`, `extractorSitemap`, `extractorHtml`, `extractorCss`, `extractorJs`, `extractorSwf`
  - `DispositionChain`: `warcWriter`, `candidates`, `disposition`
- The candidate chain runs once per outlink, not per fetched page. `CandidatesProcessor` (https://github.com/internetarchive/heritrix3/blob/master/engine/src/main/java/org/archive/crawler/postprocessor/CandidatesProcessor.java): "Processor which sends all candidate outlinks through the CandidateChain, scheduling those with non-negative status codes to the frontier." The code is `for (CrawlURI candidate: curi.getOutLinks()) { runCandidateChain(candidate, curi); }`, then `frontier.schedule(candidate)`.
- Processors annotate the same object. Extractors add outlinks to the `CrawlURI` (`curi.getOutLinks()`), and the body lives in the CrawlURI's `Recorder`.
- **Design detail: Heritrix builds no DOM.** `ExtractorHTML` (https://github.com/internetarchive/heritrix3/blob/master/modules/src/main/java/org/archive/modules/extractor/ExtractorHTML.java): "Basic link-extraction, from an HTML content-body, using regular expressions." It reads `ReplayCharSequence cs = curi.getRecorder().getContentReplayCharSequence();` and scans it with the `RELEVANT_TAG_EXTRACTOR` regex. Each extractor re-reads the recorded body, but nothing parses it into a tree.

### Checkpoints
- Docs (https://heritrix.readthedocs.io/en/latest/operating.html, "Checkpointing"):
  - What is saved: "Checkpointed state includes serialization of the main crawl job objects" plus "copies of the current set of bdbje log files." "The checkpoint directory contains all that is required to recover a crawl." "Log files are NOT copied to the checkpoint directory"; instead they are rotated with the checkpoint name as a suffix. BDB-JE files are collected with hardlinks "on systems that support them".
  - Triggers: manual (a button in the web UI or the REST API; the status shows CHECKPOINTING); periodic via "`checkpointService.checkpointIntervalMinutes`"; on graceful JVM shutdown via `checkpointOnShutdown`. "if Heritrix is killed, crashes or the server it is running on unexpectedly loses power the shutdown checkpoint will not be created." `forgetAllButLatest` keeps only the latest checkpoint.
- Defaults (https://github.com/internetarchive/heritrix3/blob/master/engine/src/main/java/org/archive/crawler/framework/CheckpointService.java): `checkpointIntervalMinutes = -1` (off), `checkpointOnShutdown = false`, `forgetAllButLatest = false`, `checkpointsDir = "checkpoints"`. **Out of the box there are no automatic checkpoints.** A checkpoint runs `startCheckpoint`/`doCheckpoint`/`finishCheckpoint` on every `Checkpointable` bean. A manual checkpoint does not pause the crawl (the shutdown hook does pause first).
- Frontier class: `org.archive.crawler.frontier.BdbFrontier` (same profile cxml). The BDB cache defaults to JE's own 60% of the heap ("if neither cachePercent or cacheSize are specified (the default), bdb uses its own default of 60%").
- How BDB JE is used (https://github.com/internetarchive/heritrix3/blob/master/commons/src/main/java/org/archive/bdb/BdbModule.java): databases are **non-transactional** (`transactional` defaults to false) and **deferred-write** (`deferredWrite = true`, and the setter forces true). The comment: "All databases opened through this module must be deferred-write, because otherwise they can't sync(), and you can't run a checkpoint without doing sync() first." `doCheckpoint` calls `oic.sync()` (object caches), `dbc.database.sync()` on each DB, a forced `bdbEnvironment.checkpoint(...)`, then `DbBackup.startBackup()`, hardlinks the `.jdb` files, writes `jdbfiles.manifest`, and calls `endBackup()`.

### Durability between checkpoints
- With deferred-write, non-transactional databases, the on-disk BDB state is only guaranteed consistent at a `sync()`, which in practice means a checkpoint or a clean close. The crash path is the frontier journal (operating.html, "Crawl Recovery"): "During normal operation, the Heritrix Frontier keeps a journal" named `frontier.recover.gz`. "If a crash occurs during a crawl, the `frontier.recover.gz` journal" can be used to "recreate the approximate status of the crawler at the time of the crash." Recovery replays the log, and checkpoints taken during the replay "will not be a valid snapshot". `recoveryLogEnabled` defaults to true in the profile.
- Mercator, which Heritrix explicitly copies (glossary: "Heritrix checkpointing is heavily influenced by Mercator checkpointing"): "any work performed after the most recent checkpoint is lost" (see section 6).
- **Takeaway:** Heritrix promises exact resume only at checkpoints, approximate resume from the recover log, and no per-URI durability.

---

## 2. Apache Nutch: parse once per segment, ParseFilters get the DOM, segment (batch) durability

**Verdict: CONFIRMED, with one nuance: parsing can also run inside the fetcher (`fetcher.parse`, default false).**

- `ParseSegment` (https://github.com/apache/nutch/blob/master/src/java/org/apache/nutch/parse/ParseSegment.java) reads `segment/content` (`FileInputFormat.addInputPath(job, new Path(segment, Content.DIR_NAME))`), and its mapper calls `parseResult = parseUtil.parse(content);` once per record. It skips segments already parsed ("Segment: {} already parsed!! Skipped parsing this segment!!"), records that were not fetched successfully, and truncated content when `parser.skip.truncated` is true (the default).
- `nutch-default.xml` (https://github.com/apache/nutch/blob/master/conf/nutch-default.xml): `fetcher.parse` = false: "If true, fetcher will parse content. Default is false, which means that a separate parsing step is required after fetching is finished." `parser.html.impl` = `neko` ("neko" uses NekoHTML, "tagsoup" uses TagSoup). `parser.skip.truncated` = true, "due to extremely high levels of CPU which parsing can sometimes take".
- One DOM per page, shared by every filter. `HtmlParser` (https://github.com/apache/nutch/blob/master/src/plugin/parse-html/src/java/org/apache/nutch/parse/html/HtmlParser.java): `root = parse(input);` builds a `DocumentFragment` once. Text, title, base and outlinks are extracted from `root` (`utils.getText(sb, root)`, `utils.getOutlinks(baseTag, l, root)`). Then `this.htmlParseFilters.filter(content, parseResult, metaTags, root);`. `root` is a local variable, not cached across pages.
- `HtmlParseFilter` (https://github.com/apache/nutch/blob/master/src/java/org/apache/nutch/parse/HtmlParseFilter.java): "Extension point for DOM-based HTML parsers. Permits one to add additional metadata to HTML parses." "All plugins found which implement this extension point are run sequentially on the parse." Signature: `ParseResult filter(Content content, ParseResult parseResult, HTMLMetaTags metaTags, DocumentFragment doc);`
- Segments (https://cwiki.apache.org/confluence/display/NUTCH/NutchTutorial): "Each segment is a set of URLs that are fetched as a unit." Subdirectories: `crawl_generate`, `crawl_fetch`, `content`, `crawl_parse`, `parse_data`, `parse_text`.
- Batch durability (my inference, not quoted from Nutch docs): each step is a Hadoop job writing a whole segment directory, and `ParseSegment` treats a segment as either parsed or not. The unit of loss on failure is the job or segment, not the page.

---

## 3. StormCrawler: ParseFilters get a DOM built once by JSoupParserBolt; staged bolts with bounded queues

**Verdict: PARTLY. True for StormCrawler 2.x. In Apache StormCrawler (current `main`, 3.x) `ParseFilter` no longer receives a DOM: the jsoup `Document` goes to the separate `JSoupFilter` interface. "Bounded" comes from `topology.max.spout.pending` and Storm's fixed-size executor queues. The fetcher's internal queues are unbounded by default.**

- **2.x** (https://github.com/DigitalPebble/storm-crawler/blob/2.10/core/src/main/java/com/digitalpebble/stormcrawler/parse/ParseFilter.java): `filter(String URL, byte[] content, DocumentFragment doc, ParseResult parse)`. The doc is "the DOM tree resulting of the parsing of the content or null if needsDOM() returns false". `needsDOM()`: "Specifies whether this filter requires a DOM representation of the document".
- **2.x JSoupParserBolt** (https://github.com/DigitalPebble/storm-crawler/blob/2.10/core/src/main/java/com/digitalpebble/stormcrawler/bolt/JSoupParserBolt.java): `jsoupDoc = Parser.htmlParser().parseInput(html, url);` runs once. Links come from `jsoupDoc.select("a[href]")`. Then `if (parseFilters.needsDOM()) { fragment = DocumentFragmentBuilder.fromJsoup(jsoupDoc); }` followed by `parseFilters.filter(url, content, fragment, parse);` and `jsoupFilters.filter(url, content, jsoupDoc, parse);`. **So 2.x parses once with jsoup and builds at most one W3C copy of the tree, and only when some filter asks for it.**
- **Apache main** (https://github.com/apache/stormcrawler/blob/main/core/src/main/java/org/apache/stormcrawler/parse/ParseFilter.java): `public abstract void filter(String url, byte[] content, ParseResult parse);`, with no DOM argument and no `needsDOM()`. `JSoupFilter` (https://github.com/apache/stormcrawler/blob/main/core/src/main/java/org/apache/stormcrawler/parse/JSoupFilter.java): "They are used exclusively by JSoupParserBolt", `filter(String url, byte[] content, org.jsoup.nodes.Document doc, ParseResult parse)`. `JSoupParserBolt` on main calls `jsoupFilters.filter(url, content, jsoupDoc, parse);` then `parseFilters.filter(url, content, parse);`. The rule still holds: one jsoup parse per page, shared by link extraction and every JSoupFilter.
- **Queues and backpressure:**
  - Storm defaults (https://github.com/apache/storm/blob/master/conf/defaults.yaml): `topology.max.spout.pending: null` (no cap unless set), `topology.executor.receive.buffer.size: 32768` ("size of recv queue for spouts & bolts"), `topology.message.timeout.secs: 30`.
  - Storm performance guide (https://storm.apache.org/releases/2.6.0/Performance.html): "`topology.max.spout.pending` limits the number of un-ACKed tuples at the spout level. Once a spout reaches this limit, the spout's nextTuple() method will not be called until some ACKs are received". "Message queues used for this purpose are of fixed but configurable size."
  - The StormCrawler archetype (https://github.com/apache/stormcrawler/blob/main/archetype/src/main/resources/archetype-resources/crawler-conf.yaml) sets `topology.max.spout.pending: 100`, `topology.message.timeout.secs: 300`, `topology.workers: 1`.
  - StormCrawler defaults (https://github.com/apache/stormcrawler/blob/main/core/src/main/resources/crawler-default.yaml): `fetcher.threads.number: 10`, `fetcher.max.queue.size: -1`, `fetcher.max.urls.in.queues: -1`, `http.content.limit: -1`. The FetcherBolt's per-host queues are unbounded unless set; the effective bound is the spout's pending cap times the number of spout tasks.
- Durability (context): Storm tuples are ack-tracked and replayed on timeout or failure. Persistent state lives in the external status store (for example OpenSearch), not in StormCrawler.

---

## 4. Scrapy: cached selector; JOBDIR persistence and crash behavior

**Verdict: Selector caching CONFIRMED. JOBDIR: CONFIRMED that it persists the queue, the dupefilter and spider state. It writes per request (queue, dupefilter) and on close (queue index or headers, spider state). There is no fsync anywhere. A hard kill can lose or corrupt state; the docs say so.**

### Selector caching
- `scrapy/http/response/text.py` (https://github.com/scrapy/scrapy/blob/master/scrapy/http/response/text.py): `selector` is a property. `if self._cached_selector is None:` it builds `Selector(self)`, stores it in `self._cached_selector`, and returns it. `xpath()` and `css()` call `self.selector.xpath(...)` and `self.selector.css(...)`. The decoded body (`_cached_ubody`) and inferred encoding (`_cached_benc`) are cached too. **The page is parsed into one lxml tree per Response, lazily, and every `css()`/`xpath()` call reuses it.** The selector holds only a weakref back to the response.

### JOBDIR
- Docs (https://docs.scrapy.org/en/latest/topics/jobs.html): JOBDIR enables "a scheduler that persists scheduled requests on disk", "a duplicates filter that persists visited requests on disk", and "an extension that keeps some spider state (key/value pairs) persistent between batches". Requests "must be serializable with pickle" (non-serializable ones stay in memory and are lost on pause). **"Forced, sudden or otherwise unclean shutdown can lead to data corruption in the job directory."**
- Defaults (https://docs.scrapy.org/en/latest/topics/settings.html): `SCHEDULER_DISK_QUEUE = 'scrapy.squeues.PickleLifoDiskQueue'`, `SCHEDULER_MEMORY_QUEUE = 'scrapy.squeues.LifoMemoryQueue'`, `SCHEDULER_PRIORITY_QUEUE` = DownloaderAwarePriorityQueue (current docs), `DUPEFILTER_CLASS = 'scrapy.dupefilters.RFPDupeFilter'`, `JOBDIR = None`.
- Scheduler (https://github.com/scrapy/scrapy/blob/master/scrapy/core/scheduler.py): the queue lives in `JOBDIR/requests.queue`. `enqueue_request` calls `_dqpush` **for every request**, so each request is serialized to the disk queue at enqueue time. The memory queue is used only if there is no JOBDIR or pickling fails. On `close()`: `state = self.dqs.close()` then `_write_dqs_state` writes `active.json` (tmp file, then `replace`, but no fsync). The class docstring says the file "is generated whenever the job stops (cleanly) and is loaded when resuming the job". If `active.json` is missing, `_read_dqs_state` returns `()`, so no queue is reattached.
- Disk queue (https://github.com/scrapy/queuelib/blob/master/queuelib/queue.py):
  - `LifoDiskQueue` (the default) writes through Python's buffered file: `self.f.write(string)` plus a size suffix. The size **header is rewritten only in `close()`**.
  - `FifoDiskQueue` uses unbuffered `os.write` per push, but `info.json` (head and tail positions) is saved only in `close()`.
  - **No `flush()` and no `os.fsync` anywhere.**
- Dupefilter (https://github.com/scrapy/scrapy/blob/master/scrapy/dupefilters.py): `Path(path, "requests.seen").open("a+b")` with default buffering. `request_seen` writes `len(fp).to_bytes(...) + fp` for each new fingerprint, with no flush or fsync. `close()` just closes the file.
- Spider state (https://github.com/scrapy/scrapy/blob/master/scrapy/extensions/spiderstate.py): loaded on `spider_opened` with `pickle.load`, saved on `spider_closed` with `pickle.dump(spider.state, f, protocol=4)` to `JOBDIR/spider.state`. **Only on a clean close.**
- **On SIGKILL (inference from the code above):**
  - Python's userspace buffers are lost: the tail of `requests.seen` and the tail of the LIFO queue file.
  - The queue index or header (`active.json`, the LIFO size header, `info.json`) reflects the last clean close, so requests enqueued since then are orphaned or misread.
  - `spider.state` is not saved.
  - Data already handed to the OS survives a process kill but not a power loss.
  - Scrapy offers resume after a clean stop only, not crash safety.

---

## 5. Crawlee (JS): CheerioCrawler parses once and exposes `$`; persistence

**Verdict: PARTLY. In the released 3.x line (npm `@crawlee/cheerio` 3.18.2), `_parseHTML` parses the body twice: once with htmlparser2 into `dom`, once with `cheerio.load(body)` into `$`. Then `$` is built once per request and shared by `enqueueLinks`, `parseWithCheerio()` and the handler. The development branch (`master`) parses once (`cheerio.load(dom)`). Persistence: CONFIRMED, `persistStorage` defaults to true and `persistStateIntervalMillis` to 60_000. Per-request queue writes are awaited but not fsynced and not atomic.**

- 3.18.2 (git head `96ed398`, https://github.com/apify/crawlee/blob/96ed398b26954f0e7818cc862f33ff4bb706c84b/packages/cheerio-crawler/src/internals/cheerio-crawler.ts): `const body = await readStreamToString(response);`, `const dom = parseDocument(body, { decodeEntities: true, xmlMode: isXml });`, `const $ = cheerio.load(body, { xmlMode: isXml, _useHtmlParser2: true })`, `return { dom, $, body, enqueueLinks: ... cheerioCrawlerEnqueueLinks({ $, ... }) }`. `parseWithCheerio` returns `context.$` (it waits for the selector first if one is given). The same code is in v3.13.0.
- master (https://github.com/apify/crawlee/blob/master/packages/cheerio-crawler/src/internals/cheerio-parser.ts): `const dom = parseDocument(body, ...)` then `const $ = cheerio.load(dom, ...)` and `return { $, body };`. This is a single parse.
- Configuration (https://crawlee.dev/js/api/core/class/Configuration), options table: `persistStateIntervalMillis` / `CRAWLEE_PERSIST_STATE_INTERVAL_MILLIS` = `60_000`; `persistStorage` / `CRAWLEE_PERSIST_STORAGE` = `true`; **`purgeOnStart` / `CRAWLEE_PURGE_ON_START` = `true`**, so default storages are wiped at start and resuming needs `purgeOnStart=false`. The `LocalEventManager` docs (https://crawlee.dev/js/api/core/class/LocalEventManager): `init` "sets up periodic `systemInfo` and `persistState` events". The interval is the 60 s above.
- Request storage guide (https://crawlee.dev/js/docs/guides/request-storage): `MemoryStorage` data "is stored in memory, while also being off-loaded to the local directory" under `{CRAWLEE_STORAGE_DIR}/request_queues/{QUEUE_ID}/` (default `./storage`).
- Memory-storage request queue at 3.18.2 (https://github.com/apify/crawlee/blob/96ed398b26954f0e7818cc862f33ff4bb706c84b/packages/memory-storage/src/resource-clients/request-queue.ts):
  - Each add, update or lock persists the request entry with `await newEntry.update(...)` / `await storageEntry.update(request)`. Locks are encoded in `orderNo`.
  - Queue metadata (including forefront ordering) is written by an un-awaited background task.
  - The factory (`fs/request-queue/index.ts`) picks `RequestQueueFileSystemEntry` when `persistStorage` is true, else `RequestQueueMemoryEntry`.
  - `fs.ts` `update()` calls `lockAndWrite(this.filePath, data)`.
  - `background-handler/fs-utils.ts` writes **directly with `writeFile(filePath, JSON.stringify(...))`**, with no temp-and-rename, under a `proper-lockfile` lock, and **no fsync**.
- **Hard kill (inference):**
  - Request entries written before the kill survive a process kill (they are in the OS page cache) but not a power loss.
  - A write in flight can leave a truncated JSON file.
  - Background metadata and anything saved on `persistState` (statistics, session pool, `useState` values) can be up to about 60 s stale.
  - In-progress requests keep their lock in `orderNo` until it expires.

---

## 6. Mercator and IRLbot

### Mercator (Heydon & Najork)
**Verdict: PARTLY. The front-end prioritizer plus per-host back-end FIFO design is real, but it is described in the 2001 follow-up (Najork & Heydon, "High-Performance Web Crawling", SRC Research Report 173), not the 1999 paper. "One thread per back-end queue" is WRONG for that design: there are about 3 times more back-end queues than threads, and threads pick whichever queue a heap says is ready. The URL-seen test with an in-memory fingerprint cache plus a disk file, merged in batches, is CONFIRMED.**

- Primary PDFs: https://marc.najork.org/papers/src173.pdf (2001, text-extractable) and https://marc.najork.org/papers/wwwmerc.pdf (1999 journal paper, a scanned image I could not extract; linked from https://marc.najork.org/).
- SRC-173 §3 "Mercator's Architecture": workers are "multiple worker threads, typically numbering in the hundreds". Each worker downloads "into a per-thread RewindInputStream (or RIS for short). A RIS is an I/O abstraction that is initialized from an arbitrary input stream, and that subsequently allows that stream's contents to be re-read multiple times." **The body is fetched once and re-read by the content-seen test and every processing module (link extractor, GIF stats, tag counter).**
- SRC-173 §3, checkpointing: a background thread wakes "by default, every 10 seconds" and "checks to see if it is time to checkpoint". Definition: "any work performed after the most recent checkpoint is lost, but none of the work up to the most recent checkpoint." "we typically checkpoint anywhere from 1 to 4 times per day."
- SRC-173 §3.1 "A Polite and Prioritizing URL Frontier":
  - The earlier frontier gave the "weak politeness guarantee": "only one thread is allowed to contact a particular web server". It drew complaints because it allowed back-to-back requests.
  - The best design: "The frontier consists of a front-end ... responsible for prioritizing URLs, and a back-end ... responsible for ensuring strong politeness." "a pluggable prioritizer component computes a priority value p between 1 and k ... and inserts u into front-end FIFO queue p." "The back-end maintains n FIFO queues, each of which is guaranteed to be non-empty and to contain URLs of only a single host, and a table T that maintains a map from hosts to back-end queues", plus "a heap ... indexed by a timestamp indicating when the web server corresponding to the queue may be contacted again."
  - "we typically use 3 times as many back-end queues as crawling threads, and we wait 10 times as long as it took us to download a URL from a host before contacting that host again." (Figure 3 label: "Backend FIFO queues (many more than worker threads)".)
  - "each of the FIFO queues stores the bulk of its URLs on disk, and buffers only a fixed number of the URLs at its head and tail in memory."
- SRC-173 §3.2 "Efficient Duplicate URL Eliminators":
  - In-memory variant: 8-byte Rabin fingerprints. "storing the checksums of 1 billion URLs in such a hash table requires slightly over 5 GB."
  - First disk variant: "By caching popular fingerprints in memory, only one in every six DUE submissions required a disk access", but each miss cost a seek (8 ms gives about 750 submissions/s, which caps the crawl at about 75 pages/s).
  - Best variant: "By buffering URLs, we can amortize the access to the disk". New fingerprints go into an in-memory table T and their URLs into a file U. When T is full, one thread atomically swaps T and U, sorts T by fingerprint, linear-merges it into the sorted disk file F, re-sorts by ordinal and adds the new URLs to the frontier. Figure 4 sizes: FP cache 2^16 entries, front and back buffers 2^21 entries each, FP disk file 100m to 1b entries. "at least twice as well as the one that is seek-limited", but throughput "deteriorates over time, because the time needed to merge T into F eventually exceeds the time required to fill T."
- 1999 paper specifics (one FIFO subqueue per worker thread, host hashed to subqueue; a 2^18-entry fingerprint cache with 66.2% hit rate) appear only in secondary course material. I could not verify them from the scanned primary PDF.

### IRLbot (Lee, Leonard, Wang, Loguinov, WWW 2008)
**Verdict: CONFIRMED.**
- PDF: https://archives.iw3c2.org/www2008/papers/pdf/p427-leeA.pdf (landing page https://archives.iw3c2.org/www2008/papers/fp865.html).
- §1.4: DRUM "can store large volumes of arbitrary hashed data on disk and implement very fast check, update, and check+update operations using bucket sort", and "for common disk and RAM size, DRUM can be thousands of times faster than prior disk-based methods."
- §4.3 "DRUM":
  - Purpose: "efficient storage of large collections of <key,value> pairs". The third operation "performs both check and update in one pass through the disk cache."
  - Mechanism: incoming `<key,value,aux>` tuples are spread "between k disk buckets ... by feeding pairs <key,value> into k memory arrays of size M each and then continuously writing them to disk as the buffers fill up". The aux data (URL text) goes to a parallel FIFO file per bucket.
  - "Once the largest bucket reaches a certain size r < R", each bucket is in turn read and sorted, then the disk cache Z is read sequentially and merged. "all buckets are checked in one pass through disk cache Z."
  - Uses: `URLseen` (check+update on 8-byte URL hashes), `RobotsCache` (asynchronous check and update), `RobotsRequested`. "all queues in Figure 2 are stored on disk."
- §4.4 "DRUM Model": per-file buffer M = 256 KB, bucket read chunk Δ = 32 MB. With R = 1 GB the optimal disk size is 4.39 TB and the quadratic term is "R/(4M) times smaller than in Mercator-B" (1,000x at 1 GB, 8,000x at 8 GB). §4.5 Table 2: DRUM stays within about 50x of optimal at 8 trillion pages, while Mercator-B and Polybot are "thousands of times larger".
- Scale (§1.4): 41 days on one server, 6,380,051,942 unique HTML pages at 319 mb/s (1,789 pages/s).

---

## 7. SQLite and rusqlite

**Verdict: CONFIRMED on every point, with two refinements. Statement journals are created only for multi-row INSERT/UPDATE that can fail midway inside a larger transaction, or when other statements are active. SAVEPOINT rollback replays the same sub-journal. rusqlite's cache is an LRU with capacity 16.**

- `synchronous` (https://www.sqlite.org/pragma.html#pragma_synchronous):
  - NORMAL: "WAL mode is always consistent with synchronous=NORMAL, but WAL mode does lose durability. A transaction committed in WAL mode with synchronous=NORMAL might roll back following a power loss or system crash. Transactions are durable across application crashes regardless of the synchronous setting or journal mode."
  - "In WAL mode when synchronous is NORMAL (1), the WAL file is synchronized before each checkpoint and the database file is synchronized after each completed checkpoint ... but no sync operations occur during most transactions. With synchronous=FULL in WAL mode, an additional sync operation of the WAL file happens after each transaction commit."
  - "EXTRA is no different from FULL in WAL mode."
  - Compile-time default (https://www.sqlite.org/compile.html#default_synchronous): `SQLITE_DEFAULT_SYNCHRONOUS` = 2 (FULL). `SQLITE_DEFAULT_WAL_SYNCHRONOUS` defaults to the same value.
- WAL (https://www.sqlite.org/wal.html):
  - §2.3: "Writers sync the WAL on every transaction commit if PRAGMA synchronous is set to FULL but omit this sync if PRAGMA synchronous is set to NORMAL." "with PRAGMA synchronous set to NORMAL, the checkpoint is the only operation to issue an I/O barrier or sync operation".
  - §2.1 / §3.1: autocheckpoint "when the WAL file reaches a threshold size of 1000 pages", run on the COMMIT that crosses it.
  - §6: a reader that is always active starves checkpoints and the WAL "will grow without bound".
- `wal_autocheckpoint` (https://www.sqlite.org/pragma.html#pragma_wal_autocheckpoint): "enabled by default with an interval of 1000". All automatic checkpoints are PASSIVE.
- `temp_store` (https://www.sqlite.org/pragma.html#pragma_temp_store): DEFAULT (0) defers to `SQLITE_TEMP_STORE` (compile default 1 = files, overridable). MEMORY (2) keeps "temporary tables and indices ... as if they were in pure in-memory databases".
- Statement journals:
  - https://www.sqlite.org/tempfiles.html §2.5: "A statement journal is only created for an UPDATE or INSERT statement that might change multiple rows of a database and which might hit a constraint or a RAISE exception within a trigger and thus need to undo partial results. If the UPDATE or INSERT is not contained within BEGIN...COMMIT and if there are no other active statements on the same database connection then no statement journal is created". It is also omitted with OR FAIL / IGNORE / REPLACE / ROLLBACK.
  - tempfiles.html §3 is internally inconsistent about whether `temp_store` covers statement journals. The source settles it. `src/global.c` (https://github.com/sqlite/sqlite/blob/master/src/global.c): "(The statement journal is also always held entirely in memory if journal_mode=MEMORY or if temp_store=MEMORY, regardless of this setting.)" and `# define SQLITE_STMTJRNL_SPILL (64*1024)`. `src/pager.c` `openSubJournal`: `if( pPager->journalMode==PAGER_JOURNALMODE_MEMORY || pPager->subjInMemory ){ nStmtSpill = -1; }`. `src/btree.c` `btreeBeginTrans`: `sqlite3PagerBegin(pPager, wrflag>1, sqlite3TempInMemory(p->db));`.
  - **Effect:** by default statement journals stay in memory up to 64 KiB and then spill to a temp file. With `temp_store=MEMORY` they never spill.
  - `SQLITE_CONFIG_STMTJRNL_SPILL` (https://www.sqlite.org/c3ref/c_config_covering_index_scan.html): "Statement journals are held in memory until their size (in bytes) exceeds this threshold ... if the threshold is -1, statement journals are always held exclusively in memory."
  - SAVEPOINT: pager.c `pagerPlaybackSavepoint`: "Pages are then played back from the sub-journal file". Savepoints and statement rollback share the sub-journal.
- `cache_size` default: -2000, about 2 MB per connection (pragma.html).
- rusqlite 0.41.1:
  - https://docs.rs/rusqlite/latest/rusqlite/struct.Connection.html: `prepare_cached` returns "a previously prepared (but not currently in-use) statement" and the statement "will be cached for reuse by future calls to prepare_cached once it is dropped". `set_prepared_statement_cache_capacity` sets "the maximum number of cached prepared statements this connection will hold." `flush_prepared_statement_cache` finalizes them all.
  - Source: `lib.rs`: `const STATEMENT_CACHE_DEFAULT_CAPACITY: usize = 16;`, passed to `StatementCache::with_capacity` in every constructor (https://docs.rs/rusqlite/latest/src/rusqlite/lib.rs.html). `cache.rs`: `pub struct StatementCache(RefCell<LruCache<Arc<str>, RawStatement>>);` with `hashlink::LruCache`. On drop a `CachedStatement` gets `clear_bindings()` and is reinserted; `discard()` prevents reinsertion (https://docs.rs/rusqlite/latest/src/rusqlite/cache.rs.html).
  - The cache is behind the `cache` feature, which **is a default feature** (https://docs.rs/crate/rusqlite/latest/features: default = `cache`, `ffi-sqlite-wasm-rs`).
  - The `RefCell` makes `Connection` `!Sync`, so the cache is per connection.

---

## 8. Group commit

**Verdict: CONFIRMED for PostgreSQL `commit_delay`/`commit_siblings` and for LevelDB and RocksDB write groups. PARTLY on "the WAL writer flushes several transactions with one fsync": for synchronous commits the group-commit leader is a committing backend inside `XLogFlush`. The WAL writer process flushes for asynchronous commits (`synchronous_commit=off`).**

- PostgreSQL 18 (https://www.postgresql.org/docs/current/runtime-config-wal.html):
  - `commit_delay` (default 0 µs): "can improve group commit throughput by allowing a larger number of transactions to commit via a single WAL flush ... a delay is only performed if at least commit_siblings other transactions are active". `commit_siblings` defaults to 5.
  - `wal_writer_delay` defaults to 200ms and `wal_writer_flush_after` to 1MB.
  - With `synchronous_commit=off`: "The maximum delay is three times wal_writer_delay."
- PostgreSQL (https://www.postgresql.org/docs/current/wal-configuration.html):
  - "commit_delay ... defines for how many microseconds a group commit leader process will sleep after acquiring a lock within XLogFlush, while group commit followers queue up behind the leader ... so that all of them will be flushed by the leader's eventual sync operation."
  - "When commit_delay is set to zero (the default), it is still possible for a form of group commit to occur ... sessions that reach the point where they need to flush their commit records during the window in which the previous flush operation (if any) is occurring."
  - Suggested starting value: half of the single 8kB flush time measured by `pg_test_fsync`.
- LevelDB `DBImpl::Write` (https://github.com/google/leveldb/blob/main/db/db_impl.cc):
  - Writers queue in `writers_` and wait until they reach the front. The front writer calls `BuildBatchGroup(&last_writer)`, then `log_->AddRecord(...)` and, if `options.sync`, `logfile_->Sync()` once for the whole group, with the mutex released.
  - Group size cap: `max_size = 1 << 20`, but `size + (128 << 10)` if the first write is ≤128 KiB.
  - "Do not include a sync write into a batch handled by a non-sync write."
- RocksDB wiki, Pipelined Write (https://github.com/facebook/rocksdb/wiki/Pipelined-Write): "By default, a single write thread queue is maintained for concurrent writers. The thread gets to the head of the queue becomes write batch group leader", "responsible for writing to WAL and memtable for the batch group". Option: `Options.enable_pipelined_write=true`.

---

## 9. spider-rs (`spider` 2.x)

**Verdict: Disk: PARTLY. With default features (2.53.9 on docs.rs, 2.54.0 on main) spider builds with `disk` (SQLite through sqlx) as "hybrid disk storage to balance memory usage". The database is a temp file deleted on drop unless `persist` is set, so it is memory offload, not crash durability or resume. Parse once: CONFIRMED. HTTP bodies are streamed chunk by chunk through a single lol_html pass with precompiled selectors while the bytes are also collected. No DOM parser (scraper, html5ever) is used for link extraction.**

- Features (https://github.com/spider-rs/spider/blob/main/spider/Cargo.toml):
  - `default = ["basic", "io_uring", "tcp_fastopen", "splice", "numa", "zero_copy"]`; `basic = ["__basic", "basic_tls"]`. `__basic` includes `"balance"`, `"disk_native_tls"`, `"priority_frontier"`, `"etag_cache"`, `"warc"` and others. `disk = ["dep:sqlx"]`.
  - `cache` = HTTP cache to disk via `http-cache-reqwest/manager-cacache`. `cache_mem` = an in-memory HTTP cache.
  - Dependency `lol_html = { version = "2" }`.
  - docs.rs features page: https://docs.rs/crate/spider/latest/features.
- README (https://github.com/spider-rs/spider/blob/main/spider/README.md): `disk`: "Enables SQLite hybrid disk storage to balance memory usage with no tls." `cache`: "Enables HTTP caching request to disk." `fs`: "Enables storing resources to disk for parsing".
- `src/features/disk.rs` (https://github.com/spider-rs/spider/blob/main/spider/src/features/disk.rs):
  - The database lives at `SQLITE_DATABASE_URL` or `std::env::temp_dir()`, named `spider_<crawl_id>_<process counter>.db`.
  - Tables `resources(url)` and `signatures(url INTEGER)`.
  - `persist` defaults to false, and `Drop` calls `delete_db_by_id()`, which removes the file.
  - The process-local counter in the name means a new process will not find the old file without extra work.
  - I did not locate the exact spill threshold in `website.rs`.
- Under the `balance` feature, page bodies can be spooled to a temp file (`html_spool_path`), and accessors reload them from there (`spider/src/page.rs`).
- Parsing (`spider/src/page.rs` and `spider/src/utils/mod.rs` on main):
  - `Page::new_page_streaming_engine` builds `lol_html::send::HtmlRewriter::new(settings, |_c: &[u8]| {})`, with handlers from `build_link_extract_handlers`. The selectors are precompiled (`element_precompiled!` is "Same as `lol_html::element!` but uses `Cow::Borrowed` to avoid re-parsing").
  - `handle_response_bytes_writer` loops over `res.bytes_stream()` and per chunk does `rewriter.write(&res_bytes)` and `collected_bytes.extend_from_slice(&res_bytes)`, then `rewriter.end()`. Chunk size is tunable via `SPIDER_STREAMING_CHUNK_SIZE`.
  - The Chrome path does the same through `ChromeStreamingExtractor` ("a single lol_html pass over the response bytes").
  - Extra passes over the bytes: `hash_html(&collected_bytes)` for the signature; `quick_xml` as a fallback for XML; an SSG regex.

---

## 10. mimalloc purge delay

**Verdict: PARTLY. The default depends on the major version: 10 ms in v1/v2, 1000 ms in v3. The Rust `mimalloc` crate now defaults to v3.**

- README (https://github.com/microsoft/mimalloc/blob/master/readme.md): `MIMALLOC_PURGE_DELAY=N`: "the delay in N milli-seconds (by default 1000 in v3) after which mimalloc will purge OS pages that are not in use. Setting N to 0 purges immediately ... Setting it to -1 disables purging completely." `MIMALLOC_PURGE_DECOMMITS` (default 1): purge means decommit (`MADV_DONTNEED`, RSS drops immediately); 0 means reset (`MADV_FREE`, RSS does not drop immediately). Listed releases: v3.4.5 (recommended), v2.4.5 (stable), v1.9.15 (legacy), all dated 2026-08-05.
- v2 source (master = `MI_MALLOC_VERSION 20405`), https://github.com/microsoft/mimalloc/blob/master/src/options.c: `{ 10, UNINIT, MI_OPTION_LEGACY(purge_delay,reset_delay) }, // purge delay in milli-seconds` and `arena_purge_mult` = 10. Header https://github.com/microsoft/mimalloc/blob/master/include/mimalloc.h: `mi_option_purge_delay, // memory purging is delayed by N milli seconds; use 0 for immediate purging or -1 for no purging at all. (=10)` and `mi_option_reset_delay = mi_option_purge_delay` (deprecated alias). Env var legacy name: `MIMALLOC_RESET_DELAY`.
- v3 source (tag v3.4.5), https://github.com/microsoft/mimalloc/blob/v3.4.5/src/options.c: `{ 1000,MI_OPTION_UNINIT, MI_OPTION_LEGACY(purge_delay,reset_delay) }` and `arena_purge_mult` = 1.
- Rust crate (https://github.com/purpleprotocol/mimalloc_rust/blob/master/README.md): "By default this library uses mimalloc v3." The `v2` feature opts back (libmimalloc-sys 0.1.49 has `v2 = []`).
- **Design note:** under v3 a freed burst keeps RSS for about 1 s by default. Set `mi_option_purge_delay` (or the env var) if RSS must drop faster.

---

## 11. Thread-safety of parsed trees (html5ever, scraper, dom_query)

**Verdict: CONFIRMED that none is shareable across threads by reference (`!Sync`). PARTLY on the reason. scraper's and dom_query's `atomic` features make the tree `Send` (movable to another thread), never `Sync`.**

- scraper 0.29.0 `Html` (https://docs.rs/scraper/latest/scraper/html/struct.Html.html), auto traits: `!Send`, `!Sync`, `!RefUnwindSafe`. Features (https://docs.rs/crate/scraper/latest/features): default `errors`, `main`; optional `atomic`, `deterministic`, `serde`. `scraper/src/lib.rs`: under `#[cfg(feature = "atomic")]`, `pub type StrTendril = tendril::Tendril<tendril::fmt::UTF8, tendril::Atomic>;`, otherwise `tendril::StrTendril` (non-atomic).
- tendril (https://docs.rs/tendril/latest/tendril/struct.Tendril.html): `impl<F, A> Send for Tendril<F, A> where F: Format, A: Atomicity + Sync`, and `impl<F, A = NonAtomic> !Sync for Tendril<F, A>`. Atomicity "is by default NonAtomic, but can be specified as Atomic to get a tendril which implements Send". So **any tendril-holding tree is at best Send, never Sync.** Inference: scraper `Html` with `atomic` is Send but `!Sync` (docs.rs renders default features only, so this is not shown there).
- dom_query 0.29.0 `Document` (https://docs.rs/dom_query/latest/dom_query/struct.Document.html): `!Send`, `!Sync`, `!Freeze`. Fields include `errors: RefCell<...>` and `quirks_mode: Cell<QuirksMode>`, so it is `!Sync` regardless of features. Features (https://docs.rs/crate/dom_query/latest/source/Cargo.toml.orig): default `markdown`; optional `atomic`, `hashbrown`, `mini_selector`, `checked-node-mutations`. Depends on html5ever 0.40.1, tendril 0.5.0, selectors 0.41.0. README (https://github.com/niklak/dom_query/blob/main/README.md): `atomic` "switches NodeData from using StrTendril to Tendril<tendril::fmt::UTF8, tendril::Atomic>. This allows NodeData and all ascending structures, including Document, to implement the Send trait". `base_uri` is not cached "to keep Document implementing the Send trait."
- html5ever is a tokenizer and tree builder. Its reference sink `markup5ever_rcdom::RcDom` (https://docs.rs/markup5ever_rcdom/latest/markup5ever_rcdom/struct.RcDom.html) is `!Send` and `!Sync` (it uses Rc).
- **Design takeaway:** one parsed tree cannot be read from several threads at once with these crates. The options are: keep all per-page work for a document on one thread or task; with `atomic`, move the tree between threads but never share it; or extract into owned, Sync data structures.

---

## 12. lol_html

**Verdict: CONFIRMED. It is a streaming rewriter with CSS-selector handlers, and many selectors are matched in one pass. Selector support is a restricted subset with no sibling combinators.**

- README (https://github.com/cloudflare/lol-html/blob/main/README.md): "streaming HTML rewriter/parser with CSS-selector based API". "It is designed to modify HTML on the fly with minimal buffering." It "can quickly handle very large documents, and operate in environments with limited memory resources."
- docs.rs, lol_html 3.0.3:
  - `HtmlRewriter` (https://docs.rs/lol_html/latest/lol_html/struct.HtmlRewriter.html): "A streaming HTML rewriter." `write` "Writes a chunk of input data to the rewriter". `end` "Should be called once the last chunk of the input is written". `RewritingError`s are unrecoverable. It is `!Sync`, and `Send` only for the `send` variant (`Settings::new_send` "Creates Settings for Sendable HtmlRewriters").
  - `Settings` (https://docs.rs/lol_html/latest/lol_html/struct.Settings.html): `append_element_content_handler` "Appends a (selector, handlers) tuple to the list of element content handlers", so any number of selectors go into one rewriter, one pass. `with_strict(true)` bails on markup that puts the parser into an ambiguous state.
  - `MemorySettings` (https://docs.rs/lol_html/latest/lol_html/struct.MemorySettings.html): `max_allowed_memory_usage` defaults to `usize::MAX`; preallocated parsing buffer 1024 bytes.
  - Selectors (https://docs.rs/lol_html/latest/lol_html/struct.Selector.html): `*`, `E`, `:nth-child(n)`, `:first-child`, `:nth-of-type(n)`, `:first-of-type`, `:not(s)`, class, id, the attribute operators (`=`, `~=`, `^=`, `$=`, `*=`, `|=`, with `i`/`s` flags), descendant `E F` and child `E > F`. **No sibling combinators (`+`, `~`).**
- Cloudflare engineering blog, "A History of HTML Parsing at Cloudflare: Part 2" (2019-11-29), https://blog.cloudflare.com/html-parsing-2/: the selector matcher is a VM that "can exist in multiple states simultaneously ... spawns multiple threads". "If selectors have common prefixes we can match them just once for all these selectors." Matching is left to right because right-to-left (as browsers do) needs stored open elements, "something that we can't do while operating with tight memory constraints". The open-element stack stores "a 64-bit integer per open element". Content outside any selector's scope is skipped without producing tokens.
- spider-rs (section 9) is a working example of several selector-based extractions merged into one streaming lol_html pass.
